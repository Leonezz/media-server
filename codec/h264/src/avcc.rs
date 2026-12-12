use wire_codec::{ByteCursor, StructSchema, WireInspect, WireInspectWith, WireSchema};

use crate::{errors::H264CodecError, nalu::NalUnit};

/// AVCC length-prefixed H.264 NALU sample sequence (ISO/IEC 14496-15).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "avcc_nalu_stream")]
#[wire_scope(entry)]
#[wire_transient(nalu_length, unit = "bytes")]
#[wire_scope(nalu)]
pub struct AvccNaluStream {
    pub nalus: Vec<NalUnit>,
}

impl WireInspectWith<u8> for AvccNaluStream {
    type Error = H264CodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(c: &mut C, length_size: u8) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let ls = usize::from(length_size.clamp(1, 4));
        let mut nalus = Vec::new();
        let mut idx = 0u32;
        while c.has_remaining() {
            let nalu = c.scope_indexed(f.entry, idx, |ec| {
                let len = match ls {
                    1 => usize::from(ec.u8(f.nalu_length)?),
                    2 => usize::from(ec.u16_be(f.nalu_length)?),
                    3 => ec.u24_be(f.nalu_length)? as usize,
                    _ => ec.u32_be(f.nalu_length)? as usize,
                };
                ec.sub_bytes(f.nalu, len, NalUnit::decode_wire)
            })?;
            nalus.push(nalu);
            idx += 1;
        }
        Ok(Self { nalus })
    }
}

#[cfg(test)]
mod tests {
    use tokio_util::bytes::Bytes;
    use wire_codec::WireInspectWith;

    use super::*;

    #[test]
    fn incomplete_length_after_a_complete_nalu_is_reported() {
        let raw = Bytes::from_static(&[0, 2, 0x09, 0xf0, 0]);
        let report = AvccNaluStream::inspect_bytes_with(raw, 2);
        assert!(report.parsed.is_err());
        assert_eq!(
            report
                .tree
                .find_by_path("entry[1].nalu_length")
                .unwrap()
                .span
                .byte_range(),
            4..5
        );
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
