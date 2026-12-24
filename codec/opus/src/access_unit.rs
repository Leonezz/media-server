//! One channel mapping can multiplex multiple elementary Opus packets.
//! Appendix B framing is mandatory for all streams except the last. The
//! stream count comes from the declaration and cannot be inferred from TOC.

use std::{fmt, num::NonZeroU8};

use tokio_util::bytes::Buf;
use wire_codec::{
    ByteCursor, ByteReader, StructSchema, SyntaxNode, WireDecodeWith, WireInspectWith, WireSchema,
};

use crate::{
    errors::{OpusCodecError, OpusCodecResult},
    head::OpusChannelMapping,
    packet::{OpusPacket, OpusPacketSummary},
};

impl OpusChannelMapping {
    pub const fn stream_count(&self) -> NonZeroU8 {
        match self {
            Self::Family0 => NonZeroU8::MIN,
            Self::Family1Vorbis { stream_count, .. }
            | Self::Family2Ambisonics { stream_count, .. }
            | Self::Family3ProjectionAmbisonics { stream_count, .. }
            | Self::Family255Discrete { stream_count, .. }
            | Self::Unknown { stream_count, .. } => *stream_count,
        }
    }

    /// Headers with an unassigned mapping may still be indexed and inspected.
    pub const fn can_render(&self) -> bool {
        !matches!(self, Self::Unknown { .. })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(
    name = "opus_access_unit",
    doc = "Multistream Opus access unit multiplexing N elementary streams declared by the channel mapping table.",
    note = "Streams 0..N-1 use RFC 6716 Appendix B self-delimiting framing; the final stream uses normal framing. All streams must span the same 48 kHz sample duration.",
    spec = media_standards::RFC7845,
    syntax = "5.1.1",
    semantics = "4.1",
    reference(spec = media_standards::RFC6716, clause = "Appendix B", role = syntax)
)]
#[wire_scope(
    streams,
    doc = "Container grouping the N multiplexed elementary Opus streams in the access unit.",
    note = "Stream count N comes from the container OpusHead or dOps channel mapping declaration.",
    syntax = "5.1.1",
    reference(spec = media_standards::RFC6716, clause = "Appendix B", role = syntax)
)]
#[wire_scope(
    stream,
    doc = "Single elementary Opus packet within the multistream access unit.",
    note = "Self-delimited (Appendix B) for all streams except the last; the first M streams are coupled stereo.",
    reference(spec = media_standards::RFC6716, clause = "3.2", role = syntax),
    reference(spec = media_standards::RFC6716, clause = "Appendix B", role = syntax)
)]
pub struct OpusAccessUnit {
    #[wire(skip)]
    pub packets: Vec<OpusPacket>,
}

impl OpusAccessUnit {
    pub fn is_contextual(node: &SyntaxNode) -> bool {
        node.desc == Self::F.streams.descriptor()
    }

    /// Validate packet framing and the common duration without allocating.
    /// Independent streams can use different frame counts.
    pub fn samples_48k(data: &[u8], count: NonZeroU8) -> OpusCodecResult<u32> {
        let mut cursor = ByteReader::from_slice(data);
        streams(&mut cursor, count, |c, _, delimited| {
            OpusPacketSummary::inspect_stream(c, delimited)
                .map(OpusPacketSummary::total_samples_48k)
        })
    }
}

pub(crate) fn streams<C, E>(
    cursor: &mut C,
    count: NonZeroU8,
    mut read: impl FnMut(&mut C, usize, bool) -> Result<u32, E>,
) -> Result<u32, E>
where
    C: ByteCursor,
    E: From<OpusCodecError> + fmt::Display,
{
    cursor.scope(OpusAccessUnit::F.streams, |c| {
        let mut duration = 0;
        for i in 0..count.get() {
            let samples = c.scope_indexed(OpusAccessUnit::F.stream, i.into(), |stream| {
                read(stream, i as usize, i + 1 < count.get())
            })?;
            if i != 0 && duration != samples {
                return Err(OpusCodecError::StreamDuration {
                    stream: i,
                    expected: duration,
                    actual: samples,
                }
                .into());
            }
            duration = samples;
        }
        Ok(duration)
    })
}

impl WireInspectWith<NonZeroU8> for OpusAccessUnit {
    type Error = OpusCodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(c: &mut C, count: NonZeroU8) -> OpusCodecResult<Self> {
        let mut packets = Vec::with_capacity(count.get() as usize);
        streams::<_, OpusCodecError>(c, count, |c, _, delimited| {
            let packet = OpusPacket::read_stream(c, delimited)?;
            let samples = packet.total_samples_48k();
            packets.push(packet);
            Ok(samples)
        })?;
        Ok(Self { packets })
    }
}

impl WireDecodeWith<NonZeroU8> for OpusAccessUnit {
    type Error = OpusCodecError;
    fn decode_with<B: Buf + Clone>(
        c: &mut ByteReader<B>,
        count: NonZeroU8,
    ) -> OpusCodecResult<Self> {
        Self::decode_wire_with(c, count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio_util::bytes::Bytes;
    use wire_codec::{
        BitHit, BitPos, NodeStatus, SyntaxValue, WireCodecError, WireDecode, WireInspect,
    };

    #[test]
    fn header_timing_uses_only_the_first_streams_toc_and_count() {
        let count = NonZeroU8::new(2).unwrap();
        for (data, header_len, samples) in [
            (&[0xe0, 1, 0x11, 0xe0, 0x22][..], 1, 120),
            (&[0xe1, 1, 0x11, 0x22, 0xe8, 0x33], 1, 240),
            (&[0xe2, 1, 0, 0x11, 0xe8, 0x33], 1, 240),
            (&[0xe3, 0x42, 1, 1, 0x11, 0x22, 0, 0xe8, 0x33], 2, 240),
        ] {
            assert_eq!(OpusAccessUnit::samples_48k(data, count).unwrap(), samples);
            assert_eq!(
                OpusPacketSummary::samples_48k_from_header(&data[..header_len]).unwrap(),
                samples
            );
            assert_eq!(
                OpusPacketSummary::samples_48k_from_header(data).unwrap(),
                samples
            );
        }
        assert_eq!(
            OpusPacketSummary::samples_48k_from_header(&[0xe3, 48]).unwrap(),
            5760
        );
        assert!(matches!(
            OpusPacketSummary::samples_48k_from_header(&[0xe3]),
            Err(OpusCodecError::Wire(WireCodecError::UnexpectedEof { .. }))
        ));
        for bad in [0, 49] {
            assert!(
                matches!(OpusPacketSummary::samples_48k_from_header(&[0xe3, bad]),
                Err(OpusCodecError::InvalidFrameCount(n)) if n == usize::from(bad))
            );
        }
        assert!(matches!(
            OpusAccessUnit::samples_48k(&[0xfb, 0x47, 0xff], count),
            Err(OpusCodecError::PacketDurationExceeds120Ms {
                total_samples_48k: 6720
            })
        ));
    }

    #[test]
    fn self_delimited_overruns_retain_the_packing_and_frame_index() {
        let count = NonZeroU8::new(2).unwrap();
        for (data, offset, index, field) in [
            (&[0xf8, 4, 0, 0][..], 1, 0, "frame_length"),
            (&[0xf1, 2, 0, 0], 1, 0, "frame_length"),
            (
                &[0xf2, 1, 3, 0, 0, 0],
                2,
                1,
                "frame_length_entry[1].frame_length",
            ),
            (
                &[0xf3, 0x82, 1, 3, 0, 0, 0],
                3,
                1,
                "code3_payload.frame_length_entry[1].frame_length",
            ),
            (
                &[0xf3, 0x02, 2, 0, 0],
                2,
                0,
                "code3_payload.frame_length_entry[0].frame_length",
            ),
        ] {
            let mut plain = ByteReader::from_slice(data);
            let (report, suffix) =
                OpusAccessUnit::inspect_prefix_with(Bytes::copy_from_slice(data), count);
            for err in [
                OpusAccessUnit::decode_with(&mut plain, count).unwrap_err(),
                OpusAccessUnit::samples_48k(data, count).unwrap_err(),
                report.parsed.unwrap_err(),
            ] {
                let OpusCodecError::FrameDataOverrun {
                    code,
                    index: i,
                    frame_count,
                    required: 4,
                    available,
                    self_delimited: true,
                } = err
                else {
                    panic!("{err}")
                };
                assert_eq!(code.to_bits(), data[0] & 3);
                assert_eq!(frame_count, if data[0] == 0xf8 { 1 } else { 2 });
                assert_eq!(i, index);
                assert_eq!(available, data.len() - offset - 1);
            }
            assert_eq!(plain.into_inner(), &data[offset + 1..]);
            assert_eq!(suffix.as_ref(), &data[offset + 1..]);
            let bad = report
                .tree
                .find_by_path(&format!("streams.stream[0].{field}"))
                .unwrap();
            assert_eq!(bad.status, NodeStatus::Invalid);
            assert_eq!(bad.value, SyntaxValue::UInt(data[offset].into()));
            assert_eq!(bad.span.byte_range(), offset..offset + 1);
            assert_eq!(report.tree.diagnostics[0].node_id, bad.id);
        }
    }

    #[test]
    fn self_delimiting_lengths_cover_every_packing_and_preserve_offsets() {
        let count = NonZeroU8::new(2).unwrap();
        // First stream comprises 20 ms or two 10 ms frames. The final
        // mono stream has one 20 ms frame with an implicit length.
        for (prefix, expected) in [
            (
                &[0xfc, 2, 0xa1, 0xa2][..],
                std::iter::once(2..4).collect::<Vec<_>>(),
            ),
            (&[0xf5, 1, 0xb1, 0xb2], vec![2..3, 3..4]),
            (&[0xf6, 2, 1, 0xc1, 0xc2, 0xc3], vec![3..5, 5..6]),
            (&[0xf7, 0x42, 1, 1, 0xd1, 0xd2, 0], vec![4..5, 5..6]),
            (&[0xf7, 0x82, 1, 2, 0xe1, 0xe2, 0xe3], vec![4..5, 5..7]),
        ] {
            let bytes = Bytes::from([prefix, &[0xf8, 0x12, 0x34]].concat());
            let report = OpusAccessUnit::inspect_bytes_with(bytes.clone(), count);
            let parsed = report.parsed.unwrap();
            assert_eq!(parsed.packets.len(), 2);
            assert_eq!(OpusAccessUnit::samples_48k(&bytes, count).unwrap(), 960);
            assert_eq!(
                report
                    .tree
                    .find_by_path("streams.stream[1].toc.bits.config")
                    .unwrap()
                    .value,
                SyntaxValue::UInt(31)
            );
            for (i, range) in expected.into_iter().enumerate() {
                assert_eq!(parsed.packets[0].frames[i], bytes.slice(range.clone()));
                let BitHit::Node(id) = report.tree.node_at_bit(BitPos::new(range.start as u32, 0))
                else {
                    panic!()
                };
                let node = report.tree.get(id).unwrap();
                assert_eq!(node.span.byte_range(), range);
                assert_eq!(node.desc.name, "frames");
            }
            for split in 0..bytes.len() {
                let mut chunks = std::collections::VecDeque::with_capacity(bytes.len());
                chunks.resize(bytes.len() - split, 0);
                chunks.extend(&bytes[..split]);
                chunks.drain(..bytes.len() - split);
                chunks.extend(&bytes[split..]);
                assert_eq!(
                    OpusAccessUnit::decode_with_exact(chunks, count).unwrap(),
                    parsed
                );
                let part = bytes.slice(..split);
                let plain = OpusAccessUnit::decode_with_exact(part.clone(), count);
                let traced = OpusAccessUnit::inspect_bytes_with(part.clone(), count);
                assert_eq!(plain.is_ok(), traced.parsed.is_ok());
                assert_eq!(
                    plain.is_ok(),
                    OpusAccessUnit::samples_48k(&part, count).is_ok()
                );
            }
        }
    }

    #[test]
    fn stream_duration_and_implicit_length_limits_apply_to_every_reader() {
        let count = NonZeroU8::new(2).unwrap();
        let bytes = Bytes::from_static(&[0xfc, 1, 0, 0xf0, 0]);
        let report = OpusAccessUnit::inspect_bytes_with(bytes, count);
        assert!(matches!(
            report.parsed,
            Err(OpusCodecError::StreamDuration {
                stream: 1,
                expected: 960,
                actual: 480
            })
        ));
        assert!(
            report
                .tree
                .find_by_path("streams.stream[0].frames")
                .is_some()
        );
        for head in [&[0xf8][..], &[0xf9], &[0xfa, 0], &[0xfb, 0x81]] {
            let mut bytes = head.to_vec();
            bytes.resize(head.len() + if head[0] == 0xf9 { 2552 } else { 1276 }, 0);
            assert!(matches!(
                OpusPacketSummary::inspect(&bytes),
                Err(OpusCodecError::FrameLengthTooLarge(1276))
            ));
            assert!(matches!(
                OpusPacket::decode_exact(&bytes[..]),
                Err(OpusCodecError::FrameLengthTooLarge(1276))
            ));
            let report = OpusPacket::inspect_bytes(Bytes::from(bytes));
            assert!(matches!(
                report.parsed,
                Err(OpusCodecError::FrameLengthTooLarge(1276))
            ));
            assert!(report.tree.find_by_path("toc.bits.config").is_some());
        }
    }
}
