//! RTP framing only. The track adapter validates and splits the compressed frames.
use bytes::{Buf, Bytes};
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, ByteWriter, InspectLabel, StructSchema, TextCursor,
    TextFieldError, TextInspect, WireDecode, WireEncode, WireInspect, WireSchema,
};

use crate::errors::{RtpError, RtpResult};

#[cfg(feature = "codecs")]
mod packetizer;
#[cfg(feature = "codecs")]
pub use packetizer::FramedAudioPacketizer;

/// Payloads whose sync frames carry decoder configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FramedAudio {
    Mpa,
    Ac3,
}

impl FramedAudio {
    pub const fn accepts_clock_rate(self, clock_rate: u64) -> bool {
        match self {
            Self::Mpa => clock_rate == 90_000,
            Self::Ac3 => matches!(clock_rate, 32_000 | 44_100 | 48_000),
        }
    }

    pub const fn max_frame_bytes(self) -> usize {
        match self {
            // Layer III: 320 kb/s at 32 kHz, plus padding (MPEG-1/2 only).
            Self::Mpa => 1441,
            Self::Ac3 => 3840,
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::Mpa => crate::payload_types::RTP_ENCODING_MPA,
            Self::Ac3 => crate::payload_types::RTP_ENCODING_AC3,
        }
    }
}

wire_codec::value_table! {
    MpaLayer, "rtp.mpa.layer", media_standards::RFC3555, "4.1.17",
    [
        (Exact(1), Assigned, "Layer I", "MPEG audio using Layer I encoding."),
        (Exact(2), Assigned, "Layer II", "MPEG audio using Layer II encoding."),
        (Exact(3), Assigned, "Layer III", "MPEG audio using Layer III encoding."),
    ]
}

/// Optional MPEG audio mode and bitrate restrictions.
/// These cannot be verified from the negotiated decoder configuration.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "rtp_mpa_fmtp", spec = media_standards::RFC3555, semantics = "4.1.17")]
pub struct MpaFmtp {
    /// MPEG audio layer signaled for the stream.
    #[wire(values = MpaLayer)]
    pub layer: Option<u8>,
    /// Audio sampling rate in Hz. RTP timestamps still use the fixed 90 kHz clock.
    #[wire(domain = Numeric, rename = "samplerate", unit = "Hz")]
    pub sample_rate: Option<u32>,
}

impl TextInspect for MpaFmtp {
    type Error = RtpError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(c: &mut C) -> RtpResult<Self> {
        let mut out = Self::default();
        let f = &Self::F;
        let root = c.root_str();
        super::fmtp_syntax::pairs(c, |c, pair| {
            let invalid = |field| RtpError::MpaFmtp {
                parameter: pair.index,
                source: TextFieldError::invalid(field, root, pair.value),
            };
            if pair.key.eq_ignore_ascii_case("layer") {
                out.layer = Some(c.try_map_checked_uint_str(
                    f.layer,
                    pair.value,
                    |s| {
                        if s.len() != 1 {
                            return Err(invalid(f.layer));
                        }
                        s.parse::<u8>().map_err(|_| invalid(f.layer))
                    },
                    |layer| match layer {
                        3 if out.layer.is_none() => Ok(layer),
                        _ => Err(invalid(f.layer)),
                    },
                )?);
            } else if pair.key.eq_ignore_ascii_case("samplerate") {
                out.sample_rate = Some(c.try_map_checked_uint_str(
                    f.sample_rate,
                    pair.value,
                    |s| {
                        super::fmtp_syntax::decimal::<u32>(f.sample_rate, root, s).map_err(
                            |source| RtpError::MpaFmtp {
                                parameter: pair.index,
                                source,
                            },
                        )
                    },
                    |rate| match rate {
                        16_000 | 22_050 | 24_000 | 32_000 | 44_100 | 48_000
                            if out.sample_rate.is_none() =>
                        {
                            Ok(rate)
                        }
                        _ => Err(invalid(f.sample_rate)),
                    },
                )?);
            } else if !pair.key.is_empty() || pair.has_equals {
                pair.unknown(c);
                return Err(RtpError::UnsupportedMpaParameter {
                    parameter: pair.index,
                });
            }
            Ok::<_, RtpError>(())
        })?;
        Ok(out)
    }
}

/// MPEG audio payload header. A zero offset can begin an aggregate or a fragment.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "mpa_payload", spec = media_standards::RFC2250, syntax = "3.5")]
#[wire_transient(
    mbz,
    domain = Reserved,
    doc = "Reserved 16-bit field that must be zero in an MPEG audio payload header."
)]
pub struct MpaPayload {
    /// Byte offset within the MPEG audio frame. Zero starts a complete frame, aggregate, or initial fragment.
    #[wire(domain = Numeric, unit = "bytes")]
    pub frag_offset: u16,
    /// MPEG audio payload bytes carrying one or more complete frames or a single frame fragment.
    #[wire(domain = Opaque)]
    pub data: Bytes,
}

impl WireInspect for MpaPayload {
    type Error = RtpError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> RtpResult<Self> {
        let f = &Self::F;
        c.try_map_u16_be(f.mbz, |value| match value {
            0 => Ok(()),
            _ => Err(RtpError::payload_field("mpa.mbz", value, 0, 0)),
        })?;
        Ok(Self {
            frag_offset: c.u16_be(f.frag_offset)?,
            data: c.bytes(f.data, c.remaining().max(1))?,
        })
    }
}

impl WireDecode for MpaPayload {
    type Error = RtpError;
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> RtpResult<Self> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for MpaPayload {
    type Error = RtpError;
    fn encode(&self, writer: &mut ByteWriter<'_>) -> RtpResult<()> {
        if self.data.is_empty() {
            return Err(RtpError::EmptyPayload);
        }
        writer.write_u16_be(0);
        writer.write_u16_be(self.frag_offset);
        writer.write_slice(&self.data);
        Ok(())
    }
}

/// RFC 4184 §4.1.1.
#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
#[repr(u8)]
#[inspect(table = "rtp.ac3.frame_type", spec = media_standards::RFC4184, clause = "4.1.1")]
pub enum Ac3FrameType {
    /// One or more complete AC-3 frames.
    Complete = 0,
    /// Initial fragment containing at least the first five eighths of the frame.
    InitialWithFiveEighths = 1,
    /// Initial fragment containing less than the first five eighths of the frame.
    InitialShort = 2,
    /// A fragment other than the initial fragment.
    Continuation = 3,
}

impl Ac3FrameType {
    /// ATSC A/52, Table 7.34 defines the CRC1 boundary in whole 16-bit words.
    /// At 44.1 kHz this may differ from simply rounding 5 * bytes / 8.
    pub fn initial(frame_bytes: usize, first_bytes: usize) -> Self {
        let boundary = 2 * (frame_bytes / 4 + frame_bytes / 16);
        if first_bytes >= boundary {
            Self::InitialWithFiveEighths
        } else {
            Self::InitialShort
        }
    }

    fn check_nf(self, nf: u8) -> RtpResult<u8> {
        let min = if self == Self::Complete { 1 } else { 2 };
        if nf < min {
            return Err(RtpError::payload_field("ac3.nf", nf, min.into(), 255));
        }
        Ok(nf)
    }
}

/// NF counts complete frames for FT=0 and all fragments of one frame otherwise.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "ac3_payload", spec = media_standards::RFC4184, syntax = "4.1")]
#[wire_scope(
    flags,
    doc = "First payload-header byte packing the reserved bits and frame-type indicator."
)]
#[wire_transient(
    mbz,
    domain = Reserved,
    doc = "Six reserved header bits set to zero by senders and ignored by receivers."
)]
pub struct Ac3Payload {
    /// Two-bit frame type identifying complete frames (0), an initial fragment (1 or 2) or a later fragment (3).
    #[wire(values = Ac3FrameType)]
    pub ft: Ac3FrameType,
    /// Complete AC-3 frame count when ft is 0 (at least 1), or total fragments of the frame otherwise (at least 2).
    #[wire(domain = Numeric)]
    pub nf: u8,
    /// AC-3 payload bytes containing complete sync frames (ft=0) or one fragment of a single frame.
    #[wire(domain = Opaque)]
    pub data: Bytes,
}

impl WireInspect for Ac3Payload {
    type Error = RtpError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> RtpResult<Self> {
        let f = &Self::F;
        let ft = c.msb_fields::<1, _, _, RtpError, _>(f.flags, |b| {
            // RFC 4184 requires receivers to ignore the six reserved bits.
            b.u8_bits(f.mbz, 6)?;
            b.try_map_bits(f.ft, 2, |v| {
                Ok(match v {
                    0 => Ac3FrameType::Complete,
                    1 => Ac3FrameType::InitialWithFiveEighths,
                    2 => Ac3FrameType::InitialShort,
                    _ => Ac3FrameType::Continuation,
                })
            })
        })?;
        Ok(Self {
            ft,
            nf: c.try_map_u8(f.nf, |nf| ft.check_nf(nf))?,
            data: c.bytes(f.data, c.remaining().max(1))?,
        })
    }
}

impl WireDecode for Ac3Payload {
    type Error = RtpError;
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> RtpResult<Self> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for Ac3Payload {
    type Error = RtpError;
    fn encode(&self, writer: &mut ByteWriter<'_>) -> RtpResult<()> {
        self.ft.check_nf(self.nf)?;
        if self.data.is_empty() {
            return Err(RtpError::EmptyPayload);
        }
        writer.write_u8(self.ft as u8);
        writer.write_u8(self.nf);
        writer.write_slice(&self.data);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::BytesMut;
    use wire_codec::{BitHit, BitPos, NodeStatus, SyntaxTree, SyntaxValue, WireCodecError};

    fn segmented(raw: &[u8], split: usize) -> std::collections::VecDeque<u8> {
        let mut bytes = std::collections::VecDeque::with_capacity(raw.len());
        bytes.resize(bytes.capacity() - split, 0);
        bytes.extend(&raw[..split]);
        bytes.drain(..bytes.len() - split);
        bytes.extend(&raw[split..]);
        assert_eq!(bytes.as_slices(), raw.split_at(split));
        bytes
    }

    fn check_tree(tree: &SyntaxTree, fields: &[(&str, u64, u64)]) {
        let mut start = 0;
        for &(name, end, raw) in fields {
            let node = tree.find_by_path(name).unwrap();
            assert_eq!(node.span.start.to_wire_bits(), start);
            assert_eq!(node.span.end.to_wire_bits(), end);
            assert_eq!(node.status, NodeStatus::Ok);
            assert_eq!(node.value, SyntaxValue::UInt(raw));
            assert_eq!(tree.node_at_bit(node.span.start), BitHit::Node(node.id));
            start = end;
        }
        let data = tree.find_by_path("data").unwrap();
        assert_eq!(data.span.start.to_wire_bits(), start);
        assert_eq!(data.span.end, tree.root().unwrap().span.end);
        assert_eq!(tree.node_at_bit(data.span.start), BitHit::Node(data.id));
    }

    #[test]
    fn mpa_wire_ranges_and_mbz() {
        let raw = Bytes::from_static(&[0, 0, 1, 2, 0xab, 0xcd]);
        let report = MpaPayload::inspect_bytes(raw.clone());
        let parsed = report.parsed.unwrap();
        assert_eq!(
            parsed,
            MpaPayload::decode_exact(segmented(&raw, 3)).unwrap()
        );
        assert_eq!(parsed.frag_offset, 258);
        assert_eq!(&parsed.data[..], &raw[4..]);
        assert_eq!(parsed.encode_to_bytes().unwrap(), raw);
        check_tree(&report.tree, &[("mbz", 16, 0), ("frag_offset", 32, 258)]);
        for end in 0..=4 {
            let (report, rest) = MpaPayload::inspect_prefix(raw.slice(..end));
            let mut reader = ByteReader::from_bytes(raw.slice(..end));
            for error in [
                report.parsed.unwrap_err(),
                MpaPayload::decode(&mut reader).unwrap_err(),
            ] {
                assert!(matches!(
                    error,
                    RtpError::Wire(WireCodecError::UnexpectedEof { .. })
                ));
            }
            assert_eq!(reader.into_inner(), rest);
            let field = ["mbz", "mbz", "frag_offset", "frag_offset", "data"][end];
            assert_eq!(
                report.tree.find_by_path(field).unwrap().status,
                NodeStatus::Truncated
            );
        }
        let invalid = &[0, 1, 0, 0, 4][..];
        let report = MpaPayload::inspect_slice(invalid);
        assert_eq!(
            report.tree.find_by_path("mbz").unwrap().status,
            NodeStatus::Invalid
        );
        for error in [
            report.parsed.unwrap_err(),
            MpaPayload::decode_exact(invalid).unwrap_err(),
        ] {
            assert!(matches!(
                error,
                RtpError::PayloadField {
                    field: "mpa.mbz",
                    value: 1,
                    ..
                }
            ));
        }
    }

    #[test]
    fn ac3_wire_ranges_reserved_bits_and_invalid_counts() {
        let raw = Bytes::from_static(&[0xfe, 3, 0x0b, 0x77]);
        let report = Ac3Payload::inspect_bytes(raw.clone());
        let parsed = report.parsed.unwrap();
        assert_eq!(
            parsed,
            Ac3Payload::decode_exact(segmented(&raw, 1)).unwrap()
        );
        assert_eq!(parsed.ft, Ac3FrameType::InitialShort);
        let frame_type = report.tree.find_by_path("flags.ft").unwrap();
        assert_eq!(frame_type.value_info().unwrap().label, "InitialShort");
        assert_eq!(&parsed.data[..], &raw[2..]);
        check_tree(
            &report.tree,
            &[("flags.mbz", 6, 63), ("flags.ft", 8, 2), ("nf", 16, 3)],
        );
        assert_eq!(parsed.encode_to_vec().unwrap(), [2, 3, 0x0b, 0x77]);
        for end in 0..=2 {
            let report = Ac3Payload::inspect_bytes(raw.slice(..end));
            for error in [
                report.parsed.unwrap_err(),
                Ac3Payload::decode_exact(raw.slice(..end)).unwrap_err(),
            ] {
                assert!(matches!(
                    error,
                    RtpError::Wire(WireCodecError::UnexpectedEof { .. })
                ));
            }
            let field = ["flags", "nf", "data"][end];
            assert_eq!(
                report.tree.find_by_path(field).unwrap().status,
                NodeStatus::Truncated
            );
        }
        for (ft, nf) in [(0, 0), (1, 1), (2, 0), (3, 1)] {
            let bad = [ft, nf, 0x7f];
            let report = Ac3Payload::inspect_slice(&bad);
            for error in [
                report.parsed.unwrap_err(),
                Ac3Payload::decode_exact(&bad[..]).unwrap_err(),
            ] {
                assert!(matches!(
                    error,
                    RtpError::PayloadField {
                        field: "ac3.nf",
                        ..
                    }
                ));
            }
            let node = report.tree.find_by_path("nf").unwrap();
            assert_eq!(node.status, NodeStatus::Invalid);
            assert_eq!(
                report.tree.node_at_bit(BitPos::from_byte(1)),
                BitHit::Node(node.id)
            );
            assert_eq!(report.tree.diagnostics[0].node_id, node.id);
        }
        let mut output = BytesMut::from(&b"prefix"[..]);
        let bad = Ac3Payload { nf: 1, ..parsed };
        assert!(matches!(
            bad.encode(&mut ByteWriter::new(&mut output)),
            Err(RtpError::PayloadField { .. })
        ));
        assert_eq!(&output[..], b"prefix");
    }

    #[test]
    fn mpa_parameters_limit_the_stream_without_changing_the_clock() {
        let raw = "layer=3; samplerate=44100";
        let report = MpaFmtp::inspect_text(raw);
        assert_eq!(report.parsed.unwrap(), MpaFmtp::parse_text(raw).unwrap());
        let layer = report.tree.find_by_path("layer").unwrap();
        assert_eq!(layer.value_info().unwrap().label, "Layer III");
        let layers = layer.desc.semantics.values.unwrap();
        assert_eq!(layers.lookup(2).unwrap().label, "Layer II");
        assert!(layers.lookup(4).is_none());
        let rate = report.tree.find_by_path("samplerate").unwrap();
        assert_eq!(rate.value, SyntaxValue::UInt(44_100));
        assert_eq!(&raw[rate.span.byte_range()], "44100");
        for (text, field, expected) in [
            ("layer=2", "layer", SyntaxValue::UInt(2)),
            ("layer=3;layer=3", "layer", SyntaxValue::UInt(3)),
            ("layer=03", "layer", SyntaxValue::Text("03".into())),
            ("layer=+3", "layer", SyntaxValue::Text("+3".into())),
            ("samplerate=90000", "samplerate", SyntaxValue::UInt(90_000)),
        ] {
            let report = MpaFmtp::inspect_text(text);
            let node = report.tree.get(report.tree.diagnostics[0].node_id).unwrap();
            assert_eq!(node.name(), field);
            assert_eq!(node.status, NodeStatus::Invalid);
            assert_eq!(node.value, expected);
            assert_eq!(node.span.byte_range().end, text.len());
            for e in [
                MpaFmtp::parse_text(text).unwrap_err(),
                report.parsed.unwrap_err(),
            ] {
                assert!(matches!(e, RtpError::MpaFmtp { .. }));
            }
        }
    }
}
