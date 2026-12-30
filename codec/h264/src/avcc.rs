use wire_codec::{ByteCursor, LengthPrefix, StructSchema, WireInspectWith, WireSchema};

use crate::{errors::H264CodecError, nalu::NalUnit, nalu_type::NALUType, slice::AvcParameterSets};

/// Length-prefixed AVC NAL units in a sample.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "avcc_nalu_stream", spec = media_standards::ISO_14496_15_2022, syntax = "5.3")]
#[wire_scope(
    entry,
    doc = "One length-prefixed NAL unit entry in the sample stream, indexed sequentially from 0."
)]
#[wire_transient(
    nalu_length,
    quantity = PayloadBytes,
    unit = "bytes",
    doc = "Sample NAL unit length. The active AVC configuration selects the prefix width.",
    semantics = "5.3.3.1"
)]
#[wire_scope(
    nalu,
    doc = "Single NAL unit payload bounded by the entry's preceding nalu_length prefix."
)]
pub struct AvccNaluStream {
    /// Sequence of NAL units decoded from the sample's length-prefixed entries.
    #[wire(domain = Structure)]
    pub nalus: Vec<NalUnit>,
}

/// Tables selected by a sample interpreter that applies parameter sets in
/// batches. Only a PPS in the deferred batch uses its SPS table. All slices
/// in the sample use the picture table, regardless of physical NAL order.
#[derive(Clone, Copy, Debug)]
pub struct AvccSampleParameters<'a> {
    pub picture: &'a AvcParameterSets,
    /// First deferred parameter NAL ordinal and the table after that batch.
    pub deferred: Option<(usize, &'a AvcParameterSets)>,
}

enum Parameters<'a> {
    Sequential(Option<&'a AvcParameterSets>),
    Committed(AvccSampleParameters<'a>),
}

impl WireInspectWith<u8> for AvccNaluStream {
    type Error = H264CodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(c: &mut C, length_size: u8) -> Result<Self, Self::Error> {
        Self::read_sample(c, length_size, Parameters::Sequential(None))
    }
}

impl WireInspectWith<(u8, &AvcParameterSets)> for AvccNaluStream {
    type Error = H264CodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        c: &mut C,
        (length_size, sets): (u8, &AvcParameterSets),
    ) -> Result<Self, Self::Error> {
        Self::read_sample(c, length_size, Parameters::Sequential(Some(sets)))
    }
}

impl WireInspectWith<(u8, AvccSampleParameters<'_>)> for AvccNaluStream {
    type Error = H264CodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        c: &mut C,
        (length_size, sets): (u8, AvccSampleParameters<'_>),
    ) -> Result<Self, Self::Error> {
        Self::read_sample(c, length_size, Parameters::Committed(sets))
    }
}

impl AvccNaluStream {
    fn read_sample<C: ByteCursor>(
        c: &mut C,
        length_size: u8,
        parameters: Parameters<'_>,
    ) -> Result<Self, H264CodecError> {
        let mut local = None;
        let f = &Self::F;
        let prefix = match length_size {
            1 => LengthPrefix::U8,
            2 => LengthPrefix::U16Be,
            4 => LengthPrefix::U32Be,
            _ => {
                return Err(wire_codec::WireCodecError::InvalidData(
                    "invalid AVC NAL length field width",
                )
                .into());
            }
        };
        let mut nalus = Vec::new();
        let mut idx = 0u32;
        while c.has_remaining() {
            let nalu = c.scope_indexed(f.entry, idx, |ec| {
                ec.length_prefixed(f.nalu_length, prefix, f.nalu, |nc| match parameters {
                    Parameters::Sequential(sets) => NalUnit::read_nalu(nc, local.as_ref().or(sets)),
                    Parameters::Committed(sets) => {
                        NalUnit::read_with_chroma(nc, Some(sets.picture), |body| {
                            sets.deferred
                                .filter(|&(first, _)| idx as usize >= first)
                                .map_or(sets.picture, |(_, tail)| tail)
                                .pps_chroma(body)
                        })
                    }
                })
            })?;
            if C::TRACING
                && let Parameters::Sequential(sets) = parameters
                && matches!(nalu.header.nal_unit_type, NALUType::SPS | NALUType::PPS)
            {
                local
                    .get_or_insert_with(|| sets.cloned().unwrap_or_default())
                    .observe(&nalu);
            }
            nalus.push(nalu);
            idx += 1;
        }
        Ok(Self { nalus })
    }
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;
    use wire_codec::{
        BitCoding, BitHit, BitPos, NodeStatus, PayloadProgress, SyntaxValue, WireInspectWith,
    };

    use super::*;

    #[test]
    fn avcc_rejects_reserved_or_invalid_widths_even_without_a_nalu() {
        for width in [0, 3, 5, u8::MAX] {
            let report = AvccNaluStream::inspect_bytes_with(Bytes::new(), width);
            assert!(report.parsed.is_err(), "width {width}");
        }
        for width in [1u8, 2, 4] {
            let sample = Bytes::from_static(&[0, 0, 0, 2, 0x09, 0xf0]);
            let report =
                AvccNaluStream::inspect_bytes_with(sample.slice(4 - usize::from(width)..), width);
            assert_eq!(report.parsed.unwrap().nalus.len(), 1);
            let prefix = report.tree.find_by_path("entry[0].nalu_length").unwrap();
            assert_eq!(prefix.span.byte_range(), 0..usize::from(width));
            let bound = report.tree.length_bound(prefix.id).unwrap();
            assert_eq!(
                bound.payload,
                report.tree.find_by_path("entry[0].nalu").unwrap().id
            );
            assert_eq!(bound.progress, PayloadProgress::Consumed(2));
            let config = crate::avc_decoder_configuration_record::AvcDecoderConfigurationRecord::F
                .nalu_length
                .descriptor();
            assert_eq!(config.name, prefix.desc.name);
            assert_ne!(config.key, prefix.desc.key);
            assert!(config.semantics.summary.unwrap().contains("16-bit"));
            assert_eq!(
                prefix.semantics().refs().next().unwrap().citation(),
                "ISO/IEC 14496-15 §5.3.3.1"
            );
        }
    }

    #[test]
    fn incomplete_length_after_a_complete_nalu_is_reported() {
        let raw = Bytes::from_static(&[0, 2, 0x09, 0xf0, 0]);
        let report = AvccNaluStream::inspect_bytes_with(raw, 2);
        assert!(report.parsed.is_err());
        let tree = report.tree;
        assert_eq!(tree.length_bounds.len(), 1);
        let first = tree.find_by_path("entry[0].nalu").unwrap();
        assert_eq!(first.status, NodeStatus::Ok);
        assert_eq!(
            tree.length_bound(first.id).unwrap().progress,
            PayloadProgress::Consumed(2)
        );
        let second = tree.find_by_path("entry[1].nalu_length").unwrap();
        assert_eq!(second.span.byte_range(), 4..5);
        assert_eq!(second.coding, BitCoding::BytesBe(2));
        assert_eq!(second.status, NodeStatus::Truncated);
        assert!(tree.length_bound(second.id).is_none());
        assert!(tree.find_by_path("entry[1].nalu").is_none());
    }

    #[test]
    fn truncated_payload_links_the_actual_short_range_to_its_declaration() {
        let raw = Bytes::from_static(&[0, 0x40, 0x65, 1, 2, 3]);
        let report = AvccNaluStream::inspect_bytes_with(raw, 2);
        assert!(report.parsed.is_err());
        let tree = report.tree;
        let payload = tree.find_by_path("entry[0].nalu").unwrap();
        assert_eq!(payload.status, NodeStatus::Truncated);
        assert_eq!(payload.span.byte_range(), 2..6);
        let bound = tree.length_bound(payload.id).unwrap();
        assert_eq!(bound.progress, PayloadProgress::ShortBy(60));
        let prefix = tree.get(bound.prefix).unwrap();
        assert_eq!(prefix.status, NodeStatus::Ok);
        assert_eq!(prefix.value, SyntaxValue::UInt(64));
        assert_eq!(
            tree.node_at_bit(BitPos::from_byte(1)),
            BitHit::Node(prefix.id)
        );
        assert_eq!(tree.diagnostics[0].node_id, payload.id);
    }

    #[test]
    fn avcc_nalu_stream_records_length_prefix_without_byte_gaps() {
        // 4-byte length prefix (0x00000002) + AUD [0x09, 0xf0], followed by 4-byte length prefix (0x00000003) + IDR stub
        let raw = Bytes::from_static(&[
            0x00, 0x00, 0x00, 0x02, 0x09, 0xf0, 0x00, 0x00, 0x00, 0x03, 0x65, 0x88, 0x84,
        ]);
        let report = AvccNaluStream::inspect_bytes_with(raw, 4);
        let stream = report.parsed.expect("avcc stream parses");
        assert_eq!(stream.nalus.len(), 2);
        assert_eq!(stream.nalus[0].encoded_len(), 2);
        assert_eq!(stream.nalus[1].encoded_len(), 3);

        let length_spans: Vec<_> = report
            .tree
            .nodes
            .iter()
            .filter(|n| n.name() == "nalu_length")
            .map(|n| n.span.byte_range())
            .collect();
        assert_eq!(length_spans, vec![0..4, 6..10]);
    }
}
