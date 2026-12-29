//! Zero-copy byte/bitstream reader, single-pass backpatching writer, stream framer,
//! and variable-length coding primitives shared across all YAMS `codec/*` and `formats/*` crates.

extern crate self as wire_codec;

pub mod bit_reader;
pub mod bit_writer;
pub mod byte_reader;
pub mod byte_writer;
pub mod cicp;
pub mod crc;
pub mod ebsp;
pub mod errors;
pub mod inspect;
pub mod nalu;
pub mod rfc4571;
pub mod traits;
pub mod vorbis;
#[cfg(feature = "xml")]
pub mod xml;

pub use bit_reader::{BitRead, EscapedValueWidths, LsbBitReader, MsbBitReader, RbspBitReader};
pub use bit_writer::{BitWrite, LsbBitWriter, MsbBitWriter};
pub use byte_reader::{ByteReader, QUIC_VARINT_MAX, quic_varint_len, vi64_len};
pub use byte_writer::ByteWriter;
pub use errors::{TextFieldError, WireCodecError, WireCodecResult};
pub use inspect::semantics::{
    CitationPolicy, DocumentKind, FieldQuantity, InspectValues, NodeSemantics, Publisher,
    RefOrigin, RefRole, Semantics, Spec, SpecRef, ValueInfo, ValueKey, ValueStatus, ValueTable,
};
pub use inspect::{
    ArithmeticTrace, BitCoding, BitCursor, BitHit, BitInspect, BitInspectWith, BitOrder, BitPos,
    BitReadCursor, BitSpan, ByteCursor, ChildFailure, ComputedSpec, Coverage,
    DEFAULT_TABLE_INLINE_LIMIT, DelimitedFields, DisplayHint, FieldDescriptor, FieldRole,
    FieldSpec, Graft, GraftError, InspectBitReader, InspectByteReader, InspectFocus, InspectLabel,
    InspectOptions, InspectReport, InspectTextReader, LengthBound, LengthPrefix, MsbBitCursor,
    NodeId, NodeStatus, PayloadProgress, PendingNode, PlainTextReader, RbspBitCursor, ScopeSpec,
    ScopeTarget, StructSchema, SymbolScope, SyntaxAttachment, SyntaxDiagnostic, SyntaxNode,
    SyntaxTree, SyntaxValue, TableRow, TableSelection, TableWindow, TextCursor, TextInspect,
    TextInspectWith, WireInspect, WireInspectWith, decode_rbsp, inspect_rbsp, inspect_rbsp_prefix,
    subslice_byte_range,
};
pub use nalu::NaluPackaging;
pub use traits::{
    BitDecode, BitDecodeWith, BitEncode, BitEncodeWith, DEFAULT_MAX_WIRE_FRAME_LEN,
    FramedWireCodec, WireDecode, WireDecodeWith, WireEncode, WireEncodeWith, WireFrame,
};
pub use wire_macros::{InspectLabel, WireSchema};

#[cfg(test)]
mod tests {
    use bytes::{Buf, Bytes, BytesMut};
    #[cfg(feature = "framed")]
    use tokio_util::codec::{Decoder, Encoder};

    use super::*;
    use crate::nalu::{split_annexb_nalus, split_length_prefixed_nalus};

    #[test]
    fn test_byte_reader_zero_copy_slice_identity_and_ints() {
        let mut backing = BytesMut::new();
        let mut w = ByteWriter::new(&mut backing);
        w.write_u8(0xAA);
        w.write_u24_be(0x12_34_56).unwrap();
        w.write_i24_be(-33_333).unwrap();
        w.write_uleb128(0);
        w.write_uleb128(16_384);
        w.write_uleb128(0xDEAD_BEEF_CAFE);
        let payload_offset = w.len();
        w.write_slice(b"ZERO_COPY_PAYLOAD");

        let frozen = backing.freeze();
        let expected_ptr = unsafe { frozen.as_ptr().add(payload_offset) };

        let mut r = ByteReader::from_bytes(frozen);
        assert_eq!(r.peek_u8().unwrap(), 0xAA);
        assert_eq!(r.read_u8().unwrap(), 0xAA);
        assert_eq!(r.read_u24_be().unwrap(), 0x12_34_56);
        assert_eq!(r.read_i24_be().unwrap(), -33_333);
        assert_eq!(r.read_uleb128().unwrap(), 0);
        assert_eq!(r.read_uleb128().unwrap(), 16_384);
        assert_eq!(r.read_uleb128().unwrap(), 0xDEAD_BEEF_CAFE);

        let sliced = r.read_remaining_bytes();
        assert_eq!(&sliced[..], b"ZERO_COPY_PAYLOAD");
        assert_eq!(
            sliced.as_ptr(),
            expected_ptr,
            "Bytes::copy_to_bytes must return a zero-copy refcounted slice pointing to original buffer"
        );
    }

    #[test]
    fn test_byte_writer_single_pass_backpatching_slots() {
        let mut buf = BytesMut::new();
        let mut w = ByteWriter::new(&mut buf);
        w.write_u8(0x09); // e.g. FLV video tag
        let len_len = w
            .with_u24_be_len(|inner| {
                inner.write_u16_be(0xBEEF);
                inner.write_slice(b"PAYLOAD");
            })
            .unwrap();
        assert_eq!(len_len, 9);

        let mut r = ByteReader::from_slice(&buf[..]);
        assert_eq!(r.read_u8().unwrap(), 0x09);
        assert_eq!(r.read_u24_be().unwrap(), 9);
        assert_eq!(r.read_u16_be().unwrap(), 0xBEEF);
        assert_eq!(&r.read_remaining_bytes()[..], b"PAYLOAD");
    }

    pub(super) fn split_buffer(input: &[u8], split: usize) -> std::collections::VecDeque<u8> {
        let mut buf = std::collections::VecDeque::with_capacity(input.len());
        buf.resize(input.len() - split, 0);
        buf.extend(&input[..split]);
        buf.drain(..input.len() - split);
        buf.extend(&input[split..]);
        buf
    }

    #[test]
    fn bounded_reads_keep_suffixes_only_at_explicit_prefix_boundaries() {
        let input = &b"\0\x01\0\x01xy"[..];
        assert!(matches!(
            DemoTlvPacket::decode_exact(input),
            Err(WireCodecError::TrailingBytes(1))
        ));
        let (packet, suffix) = DemoTlvPacket::decode_prefix(input).unwrap();
        assert_eq!(packet.body, b"x"[..]);
        assert_eq!(suffix, b"y");
        for split in 0..=input.len() {
            let bytes = split_buffer(input, split);
            assert!(matches!(
                DemoTlvPacket::decode_exact(bytes),
                Err(WireCodecError::TrailingBytes(1))
            ));
        }
    }

    #[test]
    fn failed_nested_lengths_do_not_publish_prefixes() {
        let mut buf = BytesMut::from(&b"prefix"[..]);
        let mut w = ByteWriter::new(&mut buf);
        let failure = w.try_with_u16_be_len::<WireCodecError>(|outer| {
            outer.write_u8(5);
            outer.try_with_u24_be_len::<WireCodecError>(|inner| {
                inner.write_u16_be(3);
                Err(WireCodecError::InvalidData("abort"))
            })?;
            Ok(())
        });
        assert!(failure.is_err());
        assert!(
            w.with_u16_be_len(|inner| inner.write_slice(&vec![1; 65536]))
                .is_err()
        );
        assert_eq!(w.with_u16_be_len(|inner| inner.write_u8(7)).unwrap(), 1);
        assert_eq!(&buf[..], b"prefix\0\x01\x07");
    }

    #[test]
    fn variable_integers_obey_wire_width_and_codec_limit() {
        for len in 8..=10 {
            let mut input = vec![0xff; len];
            input[len - 1] = 1;
            for split in 0..=len {
                let mut r = ByteReader::new(split_buffer(&input, split));
                assert_eq!(
                    r.read_uleb128().unwrap(),
                    if len == 10 {
                        u64::MAX
                    } else {
                        (1u64 << (7 * (len - 1) + 1)) - 1
                    }
                );
            }
            assert_eq!(
                ByteReader::from_slice(&input)
                    .read_uleb128_bounded(8)
                    .is_ok(),
                len == 8
            );
        }
        let mut overflow = [0xff; 10];
        overflow[9] = 2;
        assert!(ByteReader::from_slice(&overflow).read_uleb128().is_err());
        let mut r = ByteReader::from_slice(&[0x40, 1, 9]);
        assert_eq!(r.peek_quic_varint().unwrap(), (1, 2));
        assert_eq!(r.try_read_quic_varint(), Some(1));
        assert_eq!(r.read_u8().unwrap(), 9);
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct DemoTlvPacket {
        kind: u16,
        body: Bytes,
    }

    impl WireDecode for DemoTlvPacket {
        type Error = WireCodecError;

        fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
            let kind = reader.read_u16_be()?;
            let len = reader.read_u16_be()? as usize;
            let body = reader.read_bytes(len)?;
            Ok(Self { kind, body })
        }
    }

    impl WireEncode for DemoTlvPacket {
        type Error = WireCodecError;

        fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
            writer.write_u16_be(self.kind);
            writer.with_u16_be_len(|w| w.write_slice(&self.body))?;
            Ok(())
        }

        fn encoded_size_hint(&self) -> usize {
            4 + self.body.len()
        }
    }

    impl WireFrame for DemoTlvPacket {
        fn peek_frame_len(buf: &[u8]) -> Result<Option<usize>, Self::Error> {
            if buf.len() < 4 {
                return Ok(None);
            }
            let len = u16::from_be_bytes([buf[2], buf[3]]) as usize;
            Ok(Some(4 + len))
        }
    }

    #[cfg(feature = "framed")]
    #[test]
    fn test_single_impl_serves_both_udp_datagram_and_tcp_partial_stream() {
        let p1 = DemoTlvPacket {
            kind: 0x4001,
            body: Bytes::from_static(b"HELLO_UDP_AND_TCP"),
        };
        let p2 = DemoTlvPacket {
            kind: 0x4002,
            body: Bytes::from_static(b"SECOND"),
        };

        // 1. UDP datagram roundtrip
        let datagram = p1.encode_to_bytes().unwrap();
        assert_eq!(DemoTlvPacket::decode_exact(datagram).unwrap(), p1);

        // 2. TCP byte-by-byte fragmented stream roundtrip using the EXACT SAME `WireDecode`
        let mut codec = FramedWireCodec::<DemoTlvPacket>::new();
        let mut wire = BytesMut::new();
        codec.encode(&p1, &mut wire).unwrap();
        codec.encode(&p2, &mut wire).unwrap();

        let mut rx = BytesMut::new();
        let mut decoded = Vec::new();
        for b in wire.iter().copied() {
            rx.extend_from_slice(&[b]);
            if let Some(pkt) = codec.decode(&mut rx).unwrap() {
                decoded.push(pkt);
            }
        }
        assert!(rx.is_empty());
        assert_eq!(decoded, vec![p1, p2]);
    }

    #[test]
    fn failed_bit_record_restores_all_starting_alignments() {
        struct Record(u32);
        impl BitEncode for Record {
            type Error = WireCodecError;
            fn encode_bits<W: BitWrite + ?Sized>(&self, w: &mut W) -> WireCodecResult<()> {
                w.write_bits(8, 0xa5)?;
                w.write_bits(self.0, 1)
            }
        }

        for bits in 0..8 {
            let mut writer = MsbBitWriter::new();
            writer.write_bits(8, 0xab).unwrap();
            writer.write_bits(bits, (1 << bits) - 1).unwrap();
            assert!(matches!(
                writer.encode_record(&Record(65)),
                Err(WireCodecError::InvalidBitCount { count: 65, .. })
            ));
            assert_eq!(writer.bits_written(), 8 + bits as usize);
            writer.write_bits(8 - bits, 0).unwrap();
            writer.encode_record(&Record(1)).unwrap();
            let prefix = (0xff00u16 >> bits) as u8;
            assert_eq!(writer.into_vec(), [0xab, prefix, 0xa5, 0x80]);
        }
    }

    #[test]
    fn test_vlc_ue_se_uvlc_ns_su_and_lsb_vp8_header() {
        let mut bw = MsbBitWriter::new();
        let ue_samples = [0u64, 1, 2, 7, 31, 127, 65_535, (1u64 << 40) + 123];
        let se_samples = [0i64, 1, -1, 2, -2, 42, -42, 100_000, -100_000];
        for &v in &ue_samples {
            bw.write_ue(v).unwrap();
        }
        for &v in &se_samples {
            bw.write_se(v).unwrap();
        }
        bw.write_uvlc(0).unwrap();
        bw.write_uvlc(999).unwrap();
        bw.write_uvlc(u32::MAX).unwrap();
        for v in 0..5u32 {
            bw.write_ns(5, v).unwrap();
        }
        bw.write_su(9, -123).unwrap();
        bw.write_su(9, 123).unwrap();

        let raw = bw.into_vec();
        let mut br = MsbBitReader::new(&raw);
        for &v in &ue_samples {
            assert_eq!(br.read_ue().unwrap(), v);
        }
        for &v in &se_samples {
            assert_eq!(br.read_se().unwrap(), v);
        }
        assert_eq!(br.read_uvlc().unwrap(), 0);
        assert_eq!(br.read_uvlc().unwrap(), 999);
        assert_eq!(br.read_uvlc().unwrap(), u32::MAX);
        for v in 0..5u32 {
            assert_eq!(br.read_ns(5).unwrap(), v);
        }
        assert_eq!(br.read_su(9).unwrap(), -123);
        assert_eq!(br.read_su(9).unwrap(), 123);

        // RFC 6386 VP8 3-byte little-endian uncompressed frame tag:
        // frame_type=0 (keyframe, 1b), version=3 (3b), show_frame=1 (1b), first_part_size=0x2A5BC (19b)
        let mut lsb_w = LsbBitWriter::new();
        lsb_w.write_bit(false);
        lsb_w.write_bits(3, 3).unwrap();
        lsb_w.write_bit(true);
        lsb_w.write_bits(19, 0x2A5BC).unwrap();
        let tag = lsb_w.into_vec();
        assert_eq!(tag.len(), 3);

        let mut lsb_r = LsbBitReader::new(&tag);
        assert!(!lsb_r.read_bit().unwrap());
        assert_eq!(lsb_r.read_bits(3).unwrap(), 3);
        assert!(lsb_r.read_bit().unwrap());
        assert_eq!(lsb_r.read_bits(19).unwrap(), 0x2A5BC);
    }

    #[test]
    fn test_streaming_rbsp_bit_reader_emulation_prevention_and_more_rbsp_data() {
        // Synthesize RBSP containing `0x00 0x00 0x00`, `0x00 0x00 0x01`, `0x00 0x00 0x03`, + 3 bits `0b101` + stop bit
        let mut bw = MsbBitWriter::new();
        bw.write_bits(24, 0x00_00_00).unwrap();
        bw.write_bits(24, 0x00_00_01).unwrap();
        bw.write_bits(24, 0x00_00_03).unwrap();
        bw.write_bits(3, 0b101).unwrap();
        bw.write_rbsp_trailing_bits();
        let ebsp = bw.into_ebsp_bytes();

        // Must contain inserted `0x03` emulation prevention bytes!
        assert!(ebsp.len() >= 13);

        let mut rr = RbspBitReader::new(&ebsp);
        assert!(rr.more_rbsp_data());
        assert_eq!(rr.read_bits(24).unwrap(), 0x00_00_00);
        assert!(rr.more_rbsp_data());
        assert_eq!(rr.read_bits(24).unwrap(), 0x00_00_01);
        assert!(rr.more_rbsp_data());
        assert_eq!(rr.read_bits(24).unwrap(), 0x00_00_03);
        assert!(rr.more_rbsp_data());
        assert_eq!(rr.read_bits(3).unwrap(), 0b101);
        // Only `rbsp_stop_one_bit` + alignment zeros remain -> `more_rbsp_data()` MUST be false!
        assert!(!rr.more_rbsp_data());
    }

    #[test]
    fn test_annexb_and_avcc_zero_copy_nalu_splitting() {
        let annexb = Bytes::from_static(&[
            0x00, 0x00, 0x00, 0x01, 0x67, 0x42, 0x80, // SPS (4-byte SC)
            0x00, 0x00, 0x01, 0x68, 0xCE, // PPS (3-byte SC)
            0x00, 0x00, 0x01, 0x65, 0xAA, 0xBB, 0xCC, // IDR (trailing NALU!)
        ]);
        let nalus = split_annexb_nalus(annexb);
        assert_eq!(nalus.len(), 3);
        assert_eq!(&nalus[0][..], &[0x67, 0x42, 0x80]);
        assert_eq!(&nalus[1][..], &[0x68, 0xCE]);
        assert_eq!(&nalus[2][..], &[0x65, 0xAA, 0xBB, 0xCC]);

        let mut avcc = BytesMut::new();
        {
            let mut w = ByteWriter::new(&mut avcc);
            nalu::write_length_prefixed_bytes(&mut w, &[0x67, 0x42], 4).unwrap();
            nalu::write_length_prefixed_bytes(&mut w, &[0x65, 0x11, 0x22], 4).unwrap();
        }
        let mut r = ByteReader::from_bytes(avcc.freeze());
        let split = split_length_prefixed_nalus(&mut r, 4).unwrap();
        assert_eq!(split.len(), 2);
        assert_eq!(&split[0][..], &[0x67, 0x42]);
        assert_eq!(&split[1][..], &[0x65, 0x11, 0x22]);
    }

    #[derive(Debug, PartialEq, Eq, WireSchema)]
    #[wire(local, doc = "Test extended UTF-8 number.")]
    struct CodedNumber {
        #[wire(local, doc = "Numerical extended UTF-8 code.")]
        value: u64,
    }
    impl WireInspect for CodedNumber {
        type Error = WireCodecError;
        const SCHEMA: &'static StructSchema = &Self::SCHEMA;
        fn decode_wire<C: ByteCursor>(c: &mut C) -> WireCodecResult<Self> {
            Ok(Self {
                value: c.utf8_uint(Self::F.value)?,
            })
        }
    }

    #[test]
    fn numerical_utf8_keeps_its_extended_width_and_scalar_position() {
        // RFC 9639 §9.1.5 gives 51 billion as the seven-octet example.
        for (bytes, value) in [
            (&[0x7f][..], 127),
            (&[0xc2, 0x80], 128),
            (&[0xdf, 0xbf], 2047),
            (&[0xe0, 0xa0, 0x80], 2048),
            (&[0xed, 0xa0, 0x80], 0xd800),
            (&[0xf0, 0x90, 0x80, 0x80], 1 << 16),
            (&[0xf8, 0x88, 0x80, 0x80, 0x80], 1 << 21),
            (&[0xfc, 0x84, 0x80, 0x80, 0x80, 0x80], 1 << 26),
            (&[0xfe, 0x82, 0x80, 0x80, 0x80, 0x80, 0x80], 1 << 31),
            (&[0xfe, 0xaf, 0x9f, 0xb5, 0xa3, 0xb8, 0x80], 51_000_000_000),
            (&[0xfe, 0xbf, 0xbf, 0xbf, 0xbf, 0xbf, 0xbf], (1 << 36) - 1),
        ] {
            let mut encoded = BytesMut::new();
            ByteWriter::new(&mut encoded)
                .write_utf8_uint(value)
                .unwrap();
            assert_eq!(&encoded[..], bytes);
            for split in 0..bytes.len() {
                let a = &bytes[..split];
                let mut r = ByteReader::new(split_buffer(&[bytes, &[0xa5]].concat(), split));
                assert_eq!(CodedNumber::decode_wire(&mut r).unwrap().value, value);
                assert_eq!(r.read_u8().unwrap(), 0xa5);
                let mut prefix = ByteReader::from_slice(a);
                let (report, rest) = CodedNumber::inspect_prefix(Bytes::copy_from_slice(a));
                assert!(matches!(
                    prefix.read_utf8_uint(),
                    Err(WireCodecError::UnexpectedEof { .. })
                ));
                assert!(matches!(
                    report.parsed,
                    Err(WireCodecError::UnexpectedEof { .. })
                ));
                assert_eq!(prefix.remaining(), rest.len());
                let field = report.tree.find_by_path("value").unwrap();
                assert_eq!(field.status, NodeStatus::Truncated);
                assert_eq!(field.span.byte_range(), 0..split);
            }
            let report = CodedNumber::inspect_bytes(encoded.freeze());
            assert_eq!(report.parsed.unwrap().value, value);
            let field = report.tree.find_by_path("value").unwrap();
            assert_eq!(field.coding, BitCoding::Utf8Uint);
            assert_eq!(field.span.byte_range(), 0..bytes.len());
            assert_eq!(field.value, SyntaxValue::UInt(value));
            assert_eq!(
                report.tree.node_at_bit(field.span.start),
                BitHit::Node(field.id)
            );
        }
    }

    #[test]
    fn numerical_utf8_rejects_the_first_impossible_octet() {
        for bad in [
            &[0x80][..],
            &[0xff],
            &[0xc0],
            &[0xc1],
            &[0xc2, 0x41],
            &[0xe0, 0x9f],
            &[0xf0, 0x8f],
            &[0xf8, 0x87],
            &[0xfc, 0x83],
            &[0xfe, 0x81],
            &[0xfe, 0x82, 0x80, 0x80, 0x80, 0x80, 0xc0],
        ] {
            let mut r = ByteReader::new(split_buffer(&[bad, &[0x80]].concat(), bad.len()));
            assert!(matches!(
                r.read_utf8_uint(),
                Err(WireCodecError::InvalidData(_))
            ));
            assert_eq!(r.remaining(), 1);
            let (report, suffix) = CodedNumber::inspect_prefix([bad, &[0x80]].concat().into());
            assert_eq!(&suffix[..], &[0x80]);
            assert!(matches!(report.parsed, Err(WireCodecError::InvalidData(_))));
            let field = report.tree.find_by_path("value").unwrap();
            assert_eq!(field.status, NodeStatus::Invalid);
            assert_eq!(field.span.byte_range(), 0..bad.len());
            assert_eq!(report.tree.diagnostics[0].span, field.span);
        }
        let mut prefix = BytesMut::from(&[1, 2][..]);
        assert!(matches!(
            ByteWriter::new(&mut prefix).write_utf8_uint(1 << 36),
            Err(WireCodecError::VarIntOverflow(_))
        ));
        assert_eq!(&prefix[..], &[1, 2]);
    }

    #[test]
    fn vi64_examples_boundaries_and_segmented_inputs() {
        // MOQT draft-23 Table 4 includes a non-minimal encoding of 37.
        for (raw, value) in [
            (&[0x25][..], 37),
            (&[0x80, 0x25], 37),
            (&[0xbb, 0xbd], 15_293),
            (&[0xed, 0x7f, 0x3e, 0x7d], 226_442_877),
            (&[0xfa, 0xa1, 0xa0, 0xe4, 0x03, 0xd8], 2_893_212_287_960),
            (
                &[0xfc, 0x89, 0x98, 0xab, 0xc6, 0x6b, 0xc0],
                151_288_809_941_952,
            ),
            (&[0xff; 9], u64::MAX),
        ] {
            for cut in 0..raw.len() {
                let mut partial = ByteReader::from_slice(&raw[..cut]);
                assert_eq!(partial.try_read_vi64(), None);
                assert_eq!(partial.remaining(), cut);
                let mut split = ByteReader::new(split_buffer(raw, cut));
                assert_eq!(split.read_vi64().unwrap(), value);
                assert_eq!(split.remaining(), 0);
            }
            let mut buf = BytesMut::new();
            ByteWriter::new(&mut buf).write_vi64(value);
            assert_eq!(&buf[..], &raw[raw.len() - vi64_len(value)..]);
        }
        for width in 1..=8 {
            let limit = 1u64 << (7 * width);
            for (value, len) in [(limit - 1, width), (limit, width + 1)] {
                let mut buf = BytesMut::new();
                ByteWriter::new(&mut buf).write_vi64(value);
                assert_eq!(buf.len(), len);
                assert_eq!(ByteReader::from_slice(&buf).read_vi64().unwrap(), value);
            }
        }
    }

    #[test]
    fn vi64_lengths_are_minimal_and_nested_writes_roll_back() {
        for (len, prefix) in [
            (0, &[0][..]),
            (127, &[0x7f]),
            (128, &[0x80, 0x80]),
            (16_383, &[0xbf, 0xff]),
            (16_384, &[0xc0, 0x40, 0]),
            (65_536, &[0xc1, 0, 0]),
        ] {
            let mut buf = BytesMut::from(&b"prefix"[..]);
            let mut w = ByteWriter::new(&mut buf);
            let bytes = (0..len).map(|i| i as u8).collect::<Vec<_>>();
            let written = w
                .try_with_vi64_len::<WireCodecError>(len, |body| {
                    body.write_slice(&bytes);
                    Ok(())
                })
                .unwrap();
            assert_eq!(written, len);
            assert_eq!(buf, [&b"prefix"[..], prefix, &bytes].concat());
        }
        let mut buf = BytesMut::from(&b"ok"[..]);
        let mut w = ByteWriter::new(&mut buf);
        let nested = |outer: &mut ByteWriter<'_>| {
            outer.try_with_vi64_len::<WireCodecError>(128, |inner| {
                inner.write_slice(&[1; 128]);
                Ok(())
            })?;
            Ok::<_, WireCodecError>(())
        };
        assert!(matches!(
            w.try_with_vi64_len(129, nested),
            Err(WireCodecError::LengthOverflow {
                value: 130,
                max: 129
            })
        ));
        assert!(matches!(
            w.try_with_vi64_len(130, |body| {
                nested(body)?;
                Err(WireCodecError::InvalidData("abort"))
            }),
            Err(WireCodecError::InvalidData("abort"))
        ));
        assert_eq!(w.as_slice(), b"ok");
        assert_eq!(w.try_with_vi64_len(130, nested).unwrap(), 130);
        assert_eq!(&buf[..6], &[b'o', b'k', 0x80, 0x82, 0x80, 0x80]);
        assert_eq!(&buf[6..], &[1; 128]);
    }

    #[test]
    fn test_quic_varint_rfc9000_boundaries_and_overflow() {
        let cases = [
            (0u64, 1usize),
            (63, 1),
            (64, 2),
            (16_383, 2),
            (16_384, 4),
            ((1 << 30) - 1, 4),
            (1 << 30, 8),
            (QUIC_VARINT_MAX, 8),
        ];
        for (val, expected_len) in cases {
            assert_eq!(quic_varint_len(val), expected_len);
            let mut buf = BytesMut::new();
            let mut w = ByteWriter::new(&mut buf);
            w.write_quic_varint(val).unwrap();
            assert_eq!(buf.len(), expected_len);

            // Truncated buffer leaves reader cursor unadvanced
            let mut partial = ByteReader::from_slice(&buf[..expected_len - 1]);
            assert_eq!(partial.try_read_quic_varint(), None);
            assert_eq!(partial.remaining(), expected_len - 1);
            assert!(partial.read_quic_varint().is_err());
            assert_eq!(partial.remaining(), expected_len - 1);

            let mut full = ByteReader::from_slice(&buf[..]);
            assert_eq!(full.peek_quic_varint().unwrap(), (val, expected_len));
            assert_eq!(full.remaining(), expected_len);
            assert_eq!(full.read_quic_varint().unwrap(), val);
            assert!(full.is_empty());
        }

        let mut buf = BytesMut::new();
        let mut w = ByteWriter::new(&mut buf);
        assert!(matches!(
            w.write_quic_varint(QUIC_VARINT_MAX + 1),
            Err(WireCodecError::VarIntOverflow("quic_varint"))
        ));
    }
}
