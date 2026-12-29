use super::errors::{RtpMpeg4Error, RtpMpeg4Result};
pub use builder::{AuHeaderBuilder, AuHeaderLayout, AuPosition};
use wire_codec::WireSchema;

pub mod builder;
pub mod packet_size;
pub mod reader;
pub mod writer;
///
/// +---------------------------------------+
/// |             AU-size                   |
/// +---------------------------------------+
/// |       AU-Index / AU-Index-delta       |
/// +---------------------------------------+
/// |            CTS-flag                   |
/// +---------------------------------------+
/// |            CTS-delta                  |
/// +---------------------------------------+
/// |            DTS-flag                   |
/// +---------------------------------------+
/// |            DTS-delta                  |
/// +---------------------------------------+
/// |            RAP-flag                   |
/// +---------------------------------------+
/// |            Stream-state               |
/// +---------------------------------------+
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuHeader {
    layout: AuHeaderLayout,
    position: AuPosition,
    pub(super) au_size: Option<u64>,
    pub(super) au_index: Option<u64>,
    pub(super) au_index_delta: Option<u64>,
    pub(super) cts_delta: Option<i64>,
    dts_delta: Option<i64>,
    rap_flag: Option<bool>,
    stream_state: Option<u64>,
}

impl AuHeader {
    pub fn au_size(&self) -> Option<u64> {
        self.au_size
    }
    pub fn au_index(&self) -> Option<u64> {
        self.au_index
    }
    pub fn au_index_delta(&self) -> Option<u64> {
        self.au_index_delta
    }
    pub fn cts_delta(&self) -> Option<i64> {
        self.cts_delta
    }
    pub fn dts_delta(&self) -> Option<i64> {
        self.dts_delta
    }
    pub fn rap_flag(&self) -> Option<bool> {
        self.rap_flag
    }
    pub fn stream_state(&self) -> Option<u64> {
        self.stream_state
    }
}

/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+- .. -+-+-+-+-+-+-+-+-+-+
/// |AU-headers-length|AU-header|AU-header|      |AU-header|padding|
/// |                 |   (1)   |   (2)   |      |   (n)   |  bits |
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+- .. -+-+-+-+-+-+-+-+-+-+
#[derive(Debug, WireSchema)]
#[wire(name = "au_header_section", spec = media_standards::RFC3640, syntax = "3.2.1")]
pub struct AuHeaderSection {
    /// Total length of the packed AU-header bit sequence in bits, excluding trailing byte-alignment padding.
    #[wire(domain = Numeric)]
    au_headers_length: u16,
    /// Byte-padded bit array of per-AU headers (ceil(au_headers_length / 8) bytes) sized by negotiated fmtp bit widths.
    #[wire(domain = Structure)]
    au_headers: Vec<AuHeader>,
}

impl AuHeaderSection {
    pub fn try_new(au_headers: Vec<AuHeader>) -> RtpMpeg4Result<Self> {
        let first = au_headers.first().ok_or(RtpMpeg4Error::AccessUnitEmpty)?;
        let mut bits = 0u16;
        for (i, header) in au_headers.iter().enumerate() {
            let valid_position = match header.position {
                AuPosition::First => i == 0,
                AuPosition::Following => i != 0,
                AuPosition::Fragment { .. } => au_headers.len() == 1,
            };
            if !valid_position || header.layout != first.layout {
                return Err(RtpMpeg4Error::SyntaxError(
                    "inconsistent AU header layout or position".into(),
                ));
            }
            bits = bits
                .checked_add(header.bits_len())
                .ok_or_else(|| RtpMpeg4Error::SyntaxError("AU headers exceed 65535 bits".into()))?;
        }
        Ok(Self {
            au_headers_length: bits,
            au_headers,
        })
    }

    pub fn headers(&self) -> &[AuHeader] {
        &self.au_headers
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::mpeg4_generic::parameters::{mode::Mode, rfc3640::RtpMpeg4Fmtp};
    use bytes::BytesMut;
    use wire_codec::{ByteWriter, WireDecodeWith, WireEncodeWith};

    #[test]
    fn size_zero_keeps_index_and_following_uses_delta() {
        let params = RtpMpeg4Fmtp {
            mode: Mode::Generic,
            size_length: Some(0),
            index_length: Some(3),
            index_delta_length: Some(2),
            cts_delta_length: Some(4),
            dts_delta_length: Some(3),
            random_access_indication: Some(true),
            stream_state_indication: Some(2),
            ..Default::default()
        };
        let layout = AuHeaderLayout::try_from(&params).unwrap();
        let first = layout
            .builder(AuPosition::First, 42, 7)
            .unwrap()
            .rap_flag(true)
            .build();
        assert_eq!(
            (first.au_size(), first.au_index(), first.au_index_delta()),
            (None, Some(7), None)
        );
        let next = layout
            .builder(AuPosition::Following, 42, 3)
            .unwrap()
            .cts_delta(-1)
            .unwrap()
            .dts_delta(-4)
            .unwrap()
            .stream_state(3)
            .unwrap()
            .build();
        assert_eq!((next.au_index(), next.au_index_delta()), (None, Some(3)));
        let section = AuHeaderSection::try_new(vec![first, next]).unwrap();
        let bytes = section.encode_with_to_bytes(&params).unwrap();
        assert_eq!(bytes.len(), section.encoded_len());
        let decoded = AuHeaderSection::decode_with_exact(bytes, &params).unwrap();
        assert_eq!(decoded.headers(), section.headers());
        assert_eq!(decoded.headers()[1].cts_delta(), Some(-1));
        assert_eq!(decoded.headers()[1].dts_delta(), Some(-4));
        assert!(
            layout
                .builder(AuPosition::Following, 1, 0)
                .unwrap()
                .cts_delta(8)
                .is_err()
        );
        assert!(layout.builder(AuPosition::First, 1, 8).is_err());
        assert!(layout.builder(AuPosition::Following, 1, 4).is_err());
        assert!(
            layout
                .builder(AuPosition::First, 1, 0)
                .unwrap()
                .cts_delta(1)
                .is_err()
        );
    }

    #[test]
    fn malformed_layout_or_section_cannot_overread_or_partially_write() {
        let params = RtpMpeg4Fmtp::default();
        let layout = AuHeaderLayout::try_from(&params).unwrap();
        assert!(layout.builder(AuPosition::First, 8192, 0).is_err());
        let first = layout.builder(AuPosition::First, 8191, 0).unwrap().build();
        let next = layout.builder(AuPosition::Following, 1, 1).unwrap().build();
        let mut too_many = vec![first.clone()];
        too_many.extend(vec![next; 4095]);
        assert!(AuHeaderSection::try_new(too_many).is_err());
        let section = AuHeaderSection::try_new(vec![first]).unwrap();
        let mut output = BytesMut::new();
        let invalid = RtpMpeg4Fmtp {
            size_length: Some(u64::MAX),
            ..params.clone()
        };
        assert!(
            section
                .encode_with(&mut ByteWriter::new(&mut output), &invalid)
                .is_err()
        );
        assert!(output.is_empty());
        assert!(AuHeaderSection::decode_with_exact(&[0, 15, 0, 0][..], &params).is_err());
        let empty = RtpMpeg4Fmtp {
            size_length: None,
            index_length: None,
            index_delta_length: None,
            ..params
        };
        assert!(AuHeaderSection::decode_with_exact(&[0, 1, 0][..], &empty).is_err());
    }
}
