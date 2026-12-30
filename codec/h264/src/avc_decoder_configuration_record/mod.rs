use wire_codec::WireSchema;

use crate::{
    errors::{H264CodecError, H264CodecResult},
    nalu::NalUnit,
    pps::Pps,
    sps::{Sps, chroma_format_idc::ChromaFormatIdc, level},
    sps_ext::SpsExt,
};

pub mod reader;
pub mod writer;

wire_codec::value_table! {
    LengthSizeMinusOne, "avcc.length_size_minus_one", media_standards::ISO_14496_15_2022, "5.3.3.1",
    [
        (Exact(0), Assigned, "1 byte", "Sample NAL units use an 8-bit length prefix."),
        (Exact(1), Assigned, "2 bytes", "Sample NAL units use a 16-bit length prefix."),
        (Exact(2), Forbidden, "Forbidden", "A three-byte sample NAL length prefix is prohibited."),
        (Exact(3), Assigned, "4 bytes", "Sample NAL units use a 32-bit length prefix."),
    ]
}

#[derive(Debug, Clone)]
pub struct ParameterSetInAvcDecoderConfigurationRecord<T> {
    pub sequence_parameter_set_length: u16, // u(16)
    pub parameter_set: T,
}

impl<T: Clone> ParameterSetInAvcDecoderConfigurationRecord<T> {
    fn try_from_encoded(parameter_set: &T, nalu: NalUnit) -> H264CodecResult<Self> {
        let sequence_parameter_set_length = u16::try_from(nalu.encoded_len())
            .map_err(|_| H264CodecError::SyntaxError("parameter set exceeds 65535 bytes".into()))?;
        Ok(Self {
            sequence_parameter_set_length,
            parameter_set: parameter_set.clone(),
        })
    }
}

impl ParameterSetInAvcDecoderConfigurationRecord<Sps> {
    pub(crate) fn try_new(parameter_set: &Sps) -> H264CodecResult<Self> {
        Self::try_from_encoded(parameter_set, parameter_set.try_to_nalu()?)
    }
}

impl ParameterSetInAvcDecoderConfigurationRecord<Pps> {
    pub(crate) fn try_new(parameter_set: &Pps) -> H264CodecResult<Self> {
        Self::try_from_encoded(parameter_set, parameter_set.try_to_nalu()?)
    }
}

#[derive(Debug, Clone, WireSchema)]
#[wire(name = "sps_ext_related", spec = media_standards::ISO_14496_15_2022, syntax = "5.3.3.1")]
#[wire_scope(
    chroma_format_byte,
    doc = "Packed byte containing six reserved one-bits and the 2-bit chroma format indicator."
)]
#[wire_scope(
    bit_depth_luma_byte,
    doc = "Packed byte containing five reserved one-bits and the 3-bit luma bit-depth offset."
)]
#[wire_scope(
    bit_depth_chroma_byte,
    doc = "Packed byte containing five reserved one-bits and the 3-bit chroma bit-depth offset."
)]
#[wire_transient(
    reserved_6_bits_1,
    domain = Reserved,
    doc = "Six reserved bits preceding chroma_format_idc, written as all ones (0b111111)."
)]
#[wire_transient(
    reserved_5_bits_1,
    domain = Reserved,
    doc = "Five reserved bits preceding bit_depth_luma_minus8, written as all ones (0b11111)."
)]
#[wire_transient(
    reserved_5_bits_1_chroma,
    domain = Reserved,
    doc = "Five reserved bits preceding bit_depth_chroma_minus8, written as all ones (0b11111)."
)]
#[wire_transient(
    num_of_sequence_parameter_ext,
    domain = Numeric,
    doc = "Number of sequence parameter set extension NAL units that follow."
)]
#[wire_transient(
    nalu_length,
    quantity = PayloadBytes,
    unit = "bytes",
    doc = "Length of a parameter-set NAL unit, encoded as a fixed 16-bit integer."
)]
#[wire_transient(
    nalu_bytes,
    domain = Structure,
    doc = "Raw NAL unit bytes of one sequence parameter set extension, sized by the preceding 16-bit length."
)]
pub struct SpsExtRelated {
    /// Two-bit chroma format indicator using the SPS chroma_format_idc code points.
    #[wire(values = ChromaFormatIdc)]
    pub chroma_format_idc: ChromaFormatIdc,
    /// Luma sample bit depth minus 8, encoded in 3 bits (actual luma bit depth is value + 8).
    #[wire(domain = Numeric)]
    bit_depth_luma_minus8: u8,
    /// Chroma sample bit depth minus 8, encoded in 3 bits (actual chroma bit depth is value + 8).
    #[wire(domain = Numeric)]
    bit_depth_chroma_minus8: u8,
    /// Length-prefixed sequence parameter set extension NAL units, indexed from 0 up to num_of_sequence_parameter_ext - 1.
    #[wire(domain = Structure)]
    sequence_parameter_set_ext: Vec<SpsExt>,
}

impl SpsExtRelated {
    pub fn try_new(
        chroma_format_idc: ChromaFormatIdc,
        bit_depth_luma_minus8: u64,
        bit_depth_chroma_minus8: u64,
        sequence_parameter_set_ext: Vec<SpsExt>,
    ) -> H264CodecResult<Self> {
        fn depth(field: &str, value: u64) -> H264CodecResult<u8> {
            u8::try_from(value).ok().filter(|&n| n <= 7).ok_or_else(|| {
                H264CodecError::SyntaxError(format!("{field} exceeds 3 bits: {value}"))
            })
        }
        let ext = Self {
            chroma_format_idc,
            bit_depth_luma_minus8: depth("bit_depth_luma_minus8", bit_depth_luma_minus8)?,
            bit_depth_chroma_minus8: depth("bit_depth_chroma_minus8", bit_depth_chroma_minus8)?,
            sequence_parameter_set_ext,
        };
        ext.extension_count()?;
        Ok(ext)
    }

    fn extension_count(&self) -> H264CodecResult<u8> {
        u8::try_from(self.sequence_parameter_set_ext.len())
            .map_err(|_| H264CodecError::SyntaxError("too many SPS extensions in AvcC".into()))
    }

    pub(crate) fn validate_header_bounds(&self) -> H264CodecResult<u8> {
        if self.bit_depth_luma_minus8 > 7 {
            return Err(H264CodecError::SyntaxError(format!(
                "bit_depth_luma_minus8 exceeds 3 bits: {}",
                self.bit_depth_luma_minus8
            )));
        }
        if self.bit_depth_chroma_minus8 > 7 {
            return Err(H264CodecError::SyntaxError(format!(
                "bit_depth_chroma_minus8 exceeds 3 bits: {}",
                self.bit_depth_chroma_minus8
            )));
        }
        self.extension_count()
    }

    pub fn bit_depth_luma_minus8(&self) -> u8 {
        self.bit_depth_luma_minus8
    }

    pub fn bit_depth_chroma_minus8(&self) -> u8 {
        self.bit_depth_chroma_minus8
    }

    pub fn extensions(&self) -> &[SpsExt] {
        &self.sequence_parameter_set_ext
    }
}

/// AVC decoder configuration record (`avcC`).
#[derive(Debug, Clone, WireSchema)]
#[wire(name = "avc_decoder_configuration_record", spec = media_standards::ISO_14496_15_2022, syntax = "5.3.3.1")]
#[wire_scope(
    nalu_length_size_byte,
    doc = "Packed byte containing six reserved one-bits and the 2-bit sample NAL length-prefix width minus one."
)]
#[wire_scope(
    sps_count_byte,
    doc = "Packed byte containing three reserved one-bits and the 5-bit sequence parameter set count."
)]
#[wire_transient(
    nalu_length,
    quantity = PayloadBytes,
    unit = "bytes",
    doc = "Length of a parameter-set NAL unit, encoded as a fixed 16-bit integer."
)]
#[wire_transient(
    nalu_bytes,
    domain = Structure,
    doc = "Raw parameter-set NAL unit bytes (SPS or PPS), bounded by the preceding 16-bit nalu_length."
)]
pub struct AvcDecoderConfigurationRecord {
    /// Version of the AVC decoder configuration record syntax (fixed to 1).
    #[wire(
        domain = Fixed,
        constraint = "5.3.3.1",
        note = "Must be one for this configuration record."
    )]
    pub configuration_version: u8,
    /// AVC profile code corresponding to the profile_idc of the sequence parameter sets.
    #[wire(values = crate::sps::ProfileIdc, rename = "AVCProfileIndication")]
    pub avc_profile_indication: u8, // u(8)
    /// SPS constraint_set0_flag through constraint_set5_flag occupy bits 7 through 2 respectively. Bits 1 and 0 are reserved as zero.
    #[wire(domain = Bitmask, hex)]
    pub profile_compatibility: u8, // u(8)
    /// SPS level_idc qualified by AVCProfileIndication and constraint_set3_flag in profile_compatibility.
    #[wire(
        contextual_values(level::Baseline, level::BaselineSet3, level::High, level::Multiview),
        rename = "AVCLevelIndication"
    )]
    pub avc_level_indication: u8, // u(8)
    /// Six reserved bits preceding lengthSizeMinusOne, written as all ones (0b111111).
    #[allow(unused)]
    #[wire(domain = Reserved)]
    pub reserved_6_bits_1: u8, // u(6), equal to 1
    /// Sample NAL length prefix width in bytes minus one.
    #[wire(
        values = LengthSizeMinusOne,
        rename = "lengthSizeMinusOne",
        constraint = "5.3.3.1",
        note = "Permitted widths are 1, 2 and 4 bytes."
    )]
    pub length_size_minus_one: u8, // u(2), in {0, 1, 3}
    /// Three reserved bits preceding numOfSequenceParameterSets, written as all ones (0b111).
    #[allow(unused)]
    #[wire(domain = Reserved)]
    pub reserved_3_bits_1: u8, // u(3), equal to 1
    /// Number of sequence parameter set NAL units in the following array (5-bit count, 0 to 31).
    #[allow(unused)]
    #[wire(domain = Numeric, rename = "numOfSequenceParameterSets")]
    pub num_of_sequence_parameter_sets: u8, // u(5)
    /// Array of 16-bit length-prefixed SPS NAL units, indexed from 0 up to numOfSequenceParameterSets - 1.
    #[wire(domain = Structure)]
    pub sequence_parameter_sets: Vec<ParameterSetInAvcDecoderConfigurationRecord<Sps>>,
    /// Number of picture parameter set NAL units in the following array (8-bit count).
    #[allow(unused)]
    #[wire(domain = Numeric, rename = "numOfPictureParameterSets")]
    pub num_of_picture_parameter_sets: u8, // u(8)
    /// Array of 16-bit length-prefixed PPS NAL units, indexed from 0 up to numOfPictureParameterSets - 1.
    #[wire(domain = Structure)]
    pub picture_parameter_sets: Vec<ParameterSetInAvcDecoderConfigurationRecord<Pps>>,
    /// Profile-dependent chroma format, luma and chroma bit depths, and sequence parameter set extensions.
    #[wire(domain = Structure)]
    pub sps_ext_related: Option<SpsExtRelated>,
}

impl AvcDecoderConfigurationRecord {
    /// ISO/IEC 14496-15, 5.3.3.1. These are counts, unlike the inclusive
    /// SPS and PPS identifiers carried by an H.264 bitstream.
    pub const MAX_SEQUENCE_PARAMETER_SETS: usize = 31;
    pub const MAX_PICTURE_PARAMETER_SETS: usize = u8::MAX as usize;
    const CONSTRAINT_SET3_SHIFT: u32 = 4;

    /// The convenience SPS belongs to the first picture's dependency chain.
    pub fn primary_sps(&self) -> Option<&Sps> {
        let first = self.picture_parameter_sets.first();
        self.sequence_parameter_sets
            .iter()
            .map(|s| &s.parameter_set)
            .find(|s| {
                first.is_none_or(|p| p.parameter_set.seq_parameter_set_id == s.seq_parameter_set_id)
            })
    }

    pub(crate) fn counts(sequences: usize, pictures: usize) -> H264CodecResult<(u8, u8)> {
        if sequences > Self::MAX_SEQUENCE_PARAMETER_SETS {
            return Err(H264CodecError::ParameterField {
                field: "num_of_sequence_parameter_sets",
            });
        }
        if pictures > Self::MAX_PICTURE_PARAMETER_SETS {
            return Err(H264CodecError::ParameterField {
                field: "num_of_picture_parameter_sets",
            });
        }
        Ok((sequences as u8, pictures as u8))
    }

    /// Build a decoder record from the in-band tables. The first picture
    /// selects the primary sequence, regardless of the order of SPS entries.
    pub fn try_from_inband_parameter_sets(
        sequences: &[Sps],
        pictures: &[Pps],
    ) -> H264CodecResult<Self> {
        let primary = pictures.first().ok_or(H264CodecError::ParameterField {
            field: "num_of_picture_parameter_sets",
        })?;
        let sps = sequences
            .iter()
            .find(|s| s.seq_parameter_set_id == primary.seq_parameter_set_id)
            .ok_or(H264CodecError::MissingSps {
                id: primary.seq_parameter_set_id,
            })?;
        let compat = (u8::from(sps.constraint_set0_flag) << 7)
            | (u8::from(sps.constraint_set1_flag) << 6)
            | (u8::from(sps.constraint_set2_flag) << 5)
            | (u8::from(sps.constraint_set3_flag) << Self::CONSTRAINT_SET3_SHIFT)
            | (u8::from(sps.constraint_set4_flag) << 3)
            | (u8::from(sps.constraint_set5_flag) << 2);

        Self::try_from_parameter_sets(
            [sps.profile_idc, compat, sps.level_idc],
            sequences,
            pictures,
        )
    }

    /// Construct avcC from the advertised profile, compatibility and level bytes.
    /// The parameter sets can be absent when signalled out of band.
    pub fn try_from_parameter_sets(
        [profile, compatibility, level]: [u8; 3],
        sps: &[Sps],
        pps: &[Pps],
    ) -> H264CodecResult<Self> {
        let (num_of_sequence_parameter_sets, num_of_picture_parameter_sets) =
            Self::counts(sps.len(), pps.len())?;
        if !sps.is_empty()
            && let Some(missing) = pps.iter().find(|p| {
                !sps.iter()
                    .any(|s| s.seq_parameter_set_id == p.seq_parameter_set_id)
            })
        {
            return Err(H264CodecError::MissingSps {
                id: missing.seq_parameter_set_id,
            });
        }
        let sps_ext_related = match profile {
            100 | 110 | 122 | 144 | 244 => {
                let fields = sps
                    .iter()
                    .find(|s| {
                        pps.first()
                            .is_none_or(|p| p.seq_parameter_set_id == s.seq_parameter_set_id)
                    })
                    .and_then(|s| s.profile_idc_related.as_ref())
                    .ok_or_else(|| {
                        H264CodecError::SyntaxError("missing high-profile SPS fields".into())
                    })?;
                Some(SpsExtRelated::try_new(
                    fields.chroma_format_idc,
                    fields.bit_depth_luma_minus8,
                    fields.bit_depth_chroma_minus8,
                    Vec::new(),
                )?)
            }
            _ => None,
        };

        Ok(Self {
            configuration_version: 1,
            avc_profile_indication: profile,
            avc_level_indication: level,
            profile_compatibility: compatibility,
            length_size_minus_one: 3,
            reserved_3_bits_1: 0b111,
            reserved_6_bits_1: 0b111_111,
            num_of_sequence_parameter_sets,
            sequence_parameter_sets: sps
                .iter()
                .map(ParameterSetInAvcDecoderConfigurationRecord::<Sps>::try_new)
                .collect::<H264CodecResult<_>>()?,
            num_of_picture_parameter_sets,
            picture_parameter_sets: pps
                .iter()
                .map(ParameterSetInAvcDecoderConfigurationRecord::<Pps>::try_new)
                .collect::<H264CodecResult<_>>()?,
            sps_ext_related,
        })
    }
}

impl TryFrom<(&Sps, &Pps)> for AvcDecoderConfigurationRecord {
    type Error = H264CodecError;

    fn try_from((sps, pps): (&Sps, &Pps)) -> H264CodecResult<Self> {
        Self::try_from_inband_parameter_sets(std::slice::from_ref(sps), std::slice::from_ref(pps))
    }
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;
    use wire_codec::{
        ByteReader, NodeStatus, PayloadProgress, SyntaxValue, WireCodecError, WireDecode,
        WireEncode, WireInspect,
    };

    use super::*;
    use crate::nalu_type::NALUType;

    #[test]
    fn profile_and_constraint_select_the_same_level_for_sps_and_avcc() {
        use wire_codec::{
            BitDecode, BitHit, RbspBitReader,
            ValueStatus::{Assigned, Reserved, Unspecified},
        };

        for (profile, flags, code, expected) in [
            (66, 0, 9, Some((Reserved, "Reserved"))),
            (66, 0, 0, Some((Reserved, "Reserved"))),
            (66, 0, 11, Some((Assigned, "Level 1.1"))),
            (66, 0x10, 11, Some((Assigned, "Level 1b"))),
            (77, 0x10, 11, Some((Assigned, "Level 1b"))),
            (88, 0x10, 11, Some((Assigned, "Level 1b"))),
            (88, 0x20, 11, Some((Assigned, "Level 1.1"))),
            (100, 0, 0, Some((Reserved, "Reserved"))),
            (100, 0, 9, Some((Assigned, "Level 1b"))),
            (100, 0x10, 11, Some((Assigned, "Level 1.1"))),
            (83, 0, 9, Some((Assigned, "Level 1b"))),
            (118, 0, 0, Some((Unspecified, "Unspecified (multiview)"))),
            (138, 0, 0, Some((Unspecified, "Unspecified (multiview)"))),
            (139, 0, 9, Some((Assigned, "Level 1b"))),
            (255, 0, 11, None),
        ] {
            let mut raw = vec![profile, flags, code];
            if matches!(profile, 83 | 100 | 118 | 138 | 139) {
                raw.extend([0xac, 0xf7, 0x90]); // additional 4:2:0 syntax
            } else {
                raw.extend([0xfb, 0xc8]);
            }
            let sps = Sps::inspect_slice(&raw);
            let plain = Sps::decode_bits(&mut RbspBitReader::new(&raw)).unwrap();
            assert_eq!(sps.parsed.unwrap().level_idc, plain.level_idc);
            assert_eq!(plain.try_to_nalu().unwrap().body.as_ref(), &raw);
            let data = [1, profile, flags, code, 0xff, 0xe0, 0];
            let config = AvcDecoderConfigurationRecord::inspect_slice(&data);
            assert_eq!(
                config.parsed.unwrap().encode_to_bytes().unwrap().as_ref(),
                &data
            );
            let plain = AvcDecoderConfigurationRecord::decode_exact(&data[..]).unwrap();
            assert_eq!(plain.avc_level_indication, code);
            for (tree, path, byte) in [
                (&sps.tree, "level_idc", 2),
                (&config.tree, "AVCLevelIndication", 3),
            ] {
                let node = tree.find_by_path(path).unwrap();
                assert_eq!(node.value, SyntaxValue::UInt(code.into()));
                assert_eq!(node.span.byte_range(), byte..byte + 1);
                assert_eq!(tree.node_at_bit(node.span.start), BitHit::Node(node.id));
                assert_eq!(
                    node.value_info().map(|v| (v.status, v.label)),
                    expected,
                    "{raw:x?}"
                );
                assert_eq!(node.meaning.as_deref(), expected.map(|(_, label)| label));
            }
        }
    }

    #[test]
    fn configuration_and_sps_share_the_raw_profile_and_level_assignments() {
        use crate::sps::ProfileIdc;
        use wire_codec::{InspectValues, SyntaxValue, ValueStatus};

        // Baseline with constraint_set3_flag and level_idc 11 indicates 1b.
        let sps = Sps::inspect_slice(&[66, 0x10, 11, 0xfb, 0xc8]);
        assert!(sps.parsed.unwrap().constraint_set3_flag);
        let config =
            AvcDecoderConfigurationRecord::inspect_slice(&[1, 66, 0x10, 11, 0xff, 0xe0, 0]);
        assert_eq!(config.parsed.unwrap().profile_compatibility, 0x10);
        for (path, sps_path, code, expected) in [
            ("AVCProfileIndication", "profile_idc", 66, "Baseline"),
            ("AVCLevelIndication", "level_idc", 11, "Level 1b"),
        ] {
            let avcc = config.tree.find_by_path(path).unwrap();
            let rbsp = sps.tree.find_by_path(sps_path).unwrap();
            assert_eq!(avcc.value, SyntaxValue::UInt(code));
            assert_eq!(rbsp.value, avcc.value);
            assert_eq!(avcc.value_info().unwrap().label, expected);
            assert!(std::ptr::eq(
                avcc.value_info().unwrap(),
                rbsp.value_info().unwrap()
            ));
        }
        for code in 0..=255 {
            let profile = if matches!(
                code,
                44 | 66
                    | 77
                    | 83
                    | 86
                    | 88
                    | 100
                    | 110
                    | 118
                    | 122
                    | 128
                    | 134
                    | 135
                    | 138
                    | 139
                    | 244
            ) {
                ValueStatus::Assigned
            } else {
                ValueStatus::Reserved
            };
            assert_eq!(ProfileIdc::TABLE.lookup(code).unwrap().status, profile);
        }
        assert!(ProfileIdc::TABLE.lookup(256).is_none());
        for (table, has_nine, multiview) in [
            (level::Baseline::TABLE, false, false),
            (level::BaselineSet3::TABLE, false, false),
            (level::High::TABLE, true, false),
            (level::Multiview::TABLE, true, true),
        ] {
            for code in 0..=255 {
                let status = match code {
                    0 if multiview => ValueStatus::Unspecified,
                    9 if has_nine => ValueStatus::Assigned,
                    10..=13 | 20..=22 | 30..=32 | 40..=42 | 50..=52 | 60..=62 => {
                        ValueStatus::Assigned
                    }
                    _ => ValueStatus::Reserved,
                };
                assert_eq!(
                    table.lookup(code).unwrap().status,
                    status,
                    "{} code {code}",
                    table.name
                );
            }
            assert!(table.lookup(256).is_none());
        }
    }

    #[test]
    fn invalid_length_size_retains_the_complete_forbidden_code() {
        use wire_codec::{SyntaxValue, ValueStatus};

        for (packed, code, expected) in [
            (0xfc, 0, "1 byte"),
            (0xfd, 1, "2 bytes"),
            (0xfe, 2, "Forbidden"),
            (0xff, 3, "4 bytes"),
        ] {
            let data = [1, 66, 0, 31, packed, 0xe0, 0];
            let report = AvcDecoderConfigurationRecord::inspect_slice(&data);
            let node = report.tree.find_by_path("lengthSizeMinusOne").unwrap();
            assert_eq!(node.value, SyntaxValue::UInt(code));
            assert_eq!(node.value_info().unwrap().label, expected);
            assert_eq!(node.span.start.to_wire_bits(), 38);
            assert_eq!(node.span.effective_bits, 2);
            let plain = AvcDecoderConfigurationRecord::decode_exact(&data[..]);
            if code == 2 {
                assert!(matches!(
                    plain,
                    Err(H264CodecError::InvalidLengthSizeMinusOne(2))
                ));
                assert!(matches!(
                    report.parsed,
                    Err(H264CodecError::InvalidLengthSizeMinusOne(2))
                ));
                assert_eq!(node.value_info().unwrap().status, ValueStatus::Forbidden);
            } else {
                assert_eq!(u64::from(plain.unwrap().length_size_minus_one), code);
                assert_eq!(
                    u64::from(report.parsed.unwrap().length_size_minus_one),
                    code
                );
            }
        }
    }

    #[test]
    fn indexes_only_fully_framed_parameter_sets_in_each_prefix() {
        // Short opaque NALs isolate framing from RBSP parsing.
        let data = [
            1, 100, 0, 31, 0xff, 0xe2, 0, 2, 0x67, 0xab, 0, 3, 0x67, 0xcd, 0xef, 2, 0, 2, 0x68,
            0x11, 0, 1, 0x68, 0xfd, 0xf8, 0xf8, 0,
        ];
        let entries = [
            (NALUType::SPS, 0, 8..10),
            (NALUType::SPS, 1, 12..15),
            (NALUType::PPS, 0, 18..20),
            (NALUType::PPS, 1, 22..23),
        ];
        for end in 0..=data.len() {
            let count = entries
                .iter()
                .take_while(|entry| entry.2.end <= end)
                .count();
            assert_eq!(
                AvcDecoderConfigurationRecord::parameter_set_ranges(&data[..end]),
                &entries[..count],
                "prefix {end}"
            );
        }
        let mut empty = data;
        empty[11] = 0;
        assert_eq!(
            AvcDecoderConfigurationRecord::parameter_set_ranges(&empty),
            &entries[..1]
        );
    }

    #[test]
    fn sps_extension_count_and_bit_depth_are_checked_before_encoding() {
        let ext = SpsExt {
            seq_parameter_set_id: 0,
            aux_format_idc: 0,
            aux_format_idc_related: None,
            additional_extension_flag: false,
        };
        let make = |luma, chroma, count| {
            SpsExtRelated::try_new(
                ChromaFormatIdc::Chroma444,
                luma,
                chroma,
                vec![ext.clone(); count],
            )
        };
        for count in [0, 1, 255] {
            let record = make(7, 6, count).unwrap();
            let encoded = record.encode_to_bytes().unwrap();
            assert_eq!(&encoded[..3], &[0xff, 0xff, 0xfe]);
            assert_eq!(usize::from(encoded[3]), count);
            let decoded = SpsExtRelated::decode_exact(encoded.clone()).unwrap();
            let report = SpsExtRelated::inspect_bytes(encoded.clone());
            assert_eq!(report.parsed.unwrap().extensions().len(), count);
            assert_eq!(report.tree.length_bounds.len(), count);
            for bound in &report.tree.length_bounds {
                let prefix = report.tree.get(bound.prefix).unwrap();
                let payload = report.tree.get(bound.payload).unwrap();
                let range = payload.span.byte_range();
                assert_eq!(prefix.span.byte_range().end, range.start);
                assert_eq!(prefix.value, SyntaxValue::UInt(range.len() as u64));
                assert_eq!(
                    bound.progress,
                    PayloadProgress::Consumed(range.len() as u32)
                );
                assert_eq!(
                    payload.value,
                    SyntaxValue::BytesRange {
                        start: range.start as u32,
                        len: range.len() as u32,
                    }
                );
            }
            assert_eq!(decoded.bit_depth_luma_minus8(), 7);
            assert_eq!(decoded.bit_depth_chroma_minus8(), 6);
            assert_eq!(decoded.extensions().len(), count);
            assert_eq!(decoded.encode_to_bytes().unwrap(), encoded);
        }
        assert!(make(0, 0, 256).is_err());
        for value in [8, 256, u64::MAX] {
            assert!(make(value, 0, 0).is_err());
            assert!(make(0, value, 0).is_err());
        }
    }

    #[test]
    fn test_avcc_high_profile_and_zero_copy_ebsp_roundtrip() {
        // Real High-profile (profile_idc = 100) SPS with emulation prevention byte `00 00 03`
        // + High-profile PPS with 8x8 transform extension (`more_rbsp_data` == true)
        let sps_ebsp = Bytes::from_static(&[
            0x67, 0x64, 0x00, 0x1f, 0xac, 0xd9, 0x40, 0x50, 0x05, 0xbb, 0x01, 0x10, 0x00, 0x00,
            0x03, 0x00, 0x10, 0x00, 0x00, 0x03, 0x03, 0xc0, 0xf1, 0x83, 0x19, 0x60,
        ]);
        let pps_ebsp = Bytes::from_static(&[0x68, 0xeb, 0xe3, 0xcb, 0x22, 0xc0]);

        let sps_nalu = NalUnit::decode_exact(sps_ebsp.clone()).unwrap();
        // Zero-copy slice directly into `sps_ebsp` preserving wire EBSP `00 00 03`
        assert_eq!(sps_nalu.body.as_ref(), &sps_ebsp[1..]);
        assert_eq!(sps_nalu.encode_to_bytes().unwrap(), sps_ebsp);

        let pps_nalu = NalUnit::decode_exact(pps_ebsp.clone()).unwrap();
        let sps = Sps::try_from(&sps_nalu).unwrap();
        let chroma = sps.effective_chroma_format();
        let pps = Pps::try_from((chroma, &pps_nalu)).unwrap();
        assert_eq!(sps.profile_idc, 100);
        assert_eq!(sps.get_video_width(), 1280);
        assert_eq!(sps.get_video_height(), 720);
        assert!(pps.more_data.is_some());

        let record = AvcDecoderConfigurationRecord::try_from((&sps, &pps)).unwrap();
        let wire = record.encode_to_bytes().unwrap();
        let entries = AvcDecoderConfigurationRecord::parameter_set_ranges(&wire);
        assert_eq!(entries.len(), 2);
        assert_eq!(&wire[entries[0].2.clone()], sps_ebsp.as_ref());
        assert_eq!(&wire[entries[1].2.clone()], pps_ebsp.as_ref());
        let decoded = AvcDecoderConfigurationRecord::decode_exact(wire.clone()).unwrap();
        let report = AvcDecoderConfigurationRecord::inspect_bytes(wire.clone());
        assert!(report.parsed.is_ok());
        let lengths = report
            .tree
            .nodes
            .iter()
            .filter(|node| {
                node.desc.key
                    == AvcDecoderConfigurationRecord::F
                        .nalu_length
                        .descriptor()
                        .key
            })
            .map(|node| node.span.byte_range())
            .collect::<Vec<_>>();
        assert_eq!(
            lengths,
            [6..8, (entries[1].2.start - 2)..entries[1].2.start]
        );
        assert_eq!(report.tree.length_bounds.len(), entries.len());
        for (bound, (_, _, range)) in report.tree.length_bounds.iter().zip(&entries) {
            let prefix = report.tree.get(bound.prefix).unwrap();
            let nalu = report.tree.get(bound.payload).unwrap();
            assert_eq!(prefix.span.byte_range(), range.start - 2..range.start);
            assert_eq!(prefix.value, SyntaxValue::UInt(range.len() as u64));
            assert_eq!(nalu.span.byte_range(), *range);
            assert_eq!(nalu.status, NodeStatus::Ok);
            assert_eq!(report.tree.length_bound(nalu.id), Some(bound));
            assert_eq!(
                bound.progress,
                PayloadProgress::Consumed(range.len() as u32)
            );
        }
        assert_eq!(decoded.avc_profile_indication, 100);
        assert_eq!(decoded.sequence_parameter_sets.len(), 1);
        assert_eq!(decoded.picture_parameter_sets.len(), 1);
        assert!(decoded.sps_ext_related.is_some());
        assert_eq!(decoded.encode_to_bytes().unwrap(), wire);

        let mut invalid = sps;
        invalid
            .profile_idc_related
            .as_mut()
            .unwrap()
            .bit_depth_luma_minus8 = 256;
        assert!(AvcDecoderConfigurationRecord::try_from((&invalid, &pps)).is_err());
    }

    #[test]
    fn round_trip_high444_predictive_avcc() {
        let wire = Bytes::from_static(&[
            0x01, 0xf4, 0x00, 0x0d, 0xff, 0xe1, 0x00, 0x1a, 0x67, 0xf4, 0x00, 0x0d, 0x91, 0x96,
            0x81, 0x41, 0x9f, 0x8d, 0xc0, 0x44, 0x00, 0x00, 0x03, 0x00, 0x04, 0x00, 0x00, 0x03,
            0x00, 0xf2, 0x3c, 0x50, 0xaa, 0x80, 0x01, 0x00, 0x05, 0x68, 0xce, 0x0f, 0x19, 0x20,
            0xff, 0xf8, 0xf8, 0x00,
        ]);
        let decoded = AvcDecoderConfigurationRecord::decode_exact(wire.clone()).unwrap();
        assert_eq!(decoded.avc_profile_indication, 244);
        let ext = decoded.sps_ext_related.as_ref().unwrap();
        assert_eq!(ext.chroma_format_idc, ChromaFormatIdc::Chroma444);
        assert_eq!(decoded.encode_to_bytes().unwrap(), wire);
    }

    const CHROMA_PATH: &str = "sps_ext_related.chroma_format_byte.chroma_format_idc";

    #[test]
    fn avcc_chroma_format_uses_sps_values_at_the_packed_wire_bits() {
        use ChromaFormatIdc::*;
        use wire_codec::{BitHit, BitPos, InspectLabel, RefOrigin, RefRole, ValueKey};

        // High 4:4:4 Predictive profile with empty SPS and PPS arrays.
        for (packed, expected) in [
            (0xfc, Monochrome),
            (0xfd, Chroma420),
            (0xfe, Chroma422),
            (0xff, Chroma444),
        ] {
            let data = [1, 244, 0, 31, 0xff, 0xe0, 0, packed, 0xf8, 0xf8, 0];
            let plain = AvcDecoderConfigurationRecord::decode_exact(&data[..]).unwrap();
            let report = AvcDecoderConfigurationRecord::inspect_slice(&data);
            for record in [plain, report.parsed.unwrap()] {
                assert_eq!(
                    record.sps_ext_related.as_ref().unwrap().chroma_format_idc,
                    expected
                );
                assert_eq!(record.encode_to_bytes().unwrap().as_ref(), &data);
            }

            let node = report.tree.find_by_path(CHROMA_PATH).unwrap();
            assert_eq!(node.span.start, BitPos::new(7, 6));
            assert_eq!(node.span.end, BitPos::new(8, 0));
            assert_eq!(node.span.effective_bits, 2);
            assert_eq!(&data[node.span.byte_range()], &[packed]);
            for bit in [6, 7] {
                assert_eq!(
                    report.tree.node_at_bit(BitPos::new(7, bit)),
                    BitHit::Node(node.id)
                );
            }
            assert_eq!(node.value_info(), expected.value_info());
            assert_eq!(
                node.value_info().unwrap().key,
                ValueKey::Exact(u64::from(packed & 3))
            );
            let semantics = node.semantics();
            assert!(semantics.sources().any(|(origin, source)| {
                origin == RefOrigin::Schema
                    && *source
                        == media_standards::ISO_14496_15_2022
                            .reference(RefRole::Syntax, Some("5.3.3.1"))
            }));
            assert!(semantics.sources().any(|(origin, source)| {
                origin == RefOrigin::Table
                    && *source
                        == media_standards::H264_V15
                            .reference(RefRole::ValueTable, Some("Table 6-1"))
            }));
        }
    }

    #[test]
    fn configuration_bounds_distinguish_short_payloads_from_rejected_nal_headers() {
        // The ordinary arrays decode a bounded child. An SPS extension consumes
        // the raw field first and validates its NAL separately.
        let sps = &[1u8, 66, 0, 31, 0xff, 0xe1][..];
        let pps = &[1u8, 66, 0, 31, 0xff, 0xe0, 1][..];
        let ext = &[1u8, 100, 0, 31, 0xff, 0xe0, 0, 0xfd, 0xf8, 0xf8, 1][..];
        for header in [sps, pps, ext] {
            let data = Bytes::from([header, &[0, 2, 0x80, 0xab, 0xcd]].concat());
            let start = header.len() + 2;
            for end in header.len()..=data.len() {
                let input = data.slice(..end);
                let mut plain = ByteReader::new(input.clone());
                let error = AvcDecoderConfigurationRecord::decode(&mut plain).unwrap_err();
                let (report, tail) = AvcDecoderConfigurationRecord::inspect_prefix(input.clone());
                let traced = report.parsed.unwrap_err();
                assert_eq!(error.to_string(), traced.to_string());
                assert_eq!(tail, plain.into_inner());
                if end < start {
                    assert!(report.tree.length_bounds.is_empty());
                    assert_eq!(tail, input.slice(header.len()..));
                    continue;
                }
                let [bound] = report.tree.length_bounds.as_slice() else {
                    panic!("a complete length must identify exactly one payload");
                };
                let prefix = report.tree.get(bound.prefix).unwrap();
                let payload = report.tree.get(bound.payload).unwrap();
                assert_eq!(prefix.span.byte_range(), header.len()..start);
                assert_eq!(payload.name(), "nalu_bytes");
                if end < start + 2 {
                    assert!(matches!(
                        error,
                        H264CodecError::Wire(WireCodecError::UnexpectedEof { .. })
                    ));
                    assert_eq!(tail, input.slice(start..));
                    assert_eq!(payload.status, NodeStatus::Truncated);
                    assert_eq!(payload.span.byte_range(), start..end);
                    assert_eq!(
                        bound.progress,
                        PayloadProgress::ShortBy((start + 2 - end) as u32)
                    );
                } else {
                    assert!(matches!(error, H264CodecError::ForbiddenZeroBitSet(0x80)));
                    assert_eq!(tail, input.slice(start + 2..));
                    if header == ext {
                        assert_eq!(payload.status, NodeStatus::Ok);
                        assert_eq!(payload.span.byte_range(), start..start + 2);
                        assert_eq!(bound.progress, PayloadProgress::Consumed(2));
                    } else {
                        assert_eq!(payload.status, NodeStatus::Invalid);
                        assert_eq!(bound.progress, PayloadProgress::Consumed(1));
                    }
                }
            }
        }
    }

    #[test]
    fn high_profile_tail_truncation_and_non_high_profile_encode_validation() {
        use wire_codec::InspectLabel;

        let full_wire: &[u8] = &[
            0x01, 0x64, 0x00, 0x1f, 0xff, 0xe0, 0x00, // High profile (100), 0 SPS, 0 PPS
            0xfd, 0xf8, 0xf8, 0x00, // 4-byte SpsExtRelated
        ];

        // 0 trailing bytes -> omitted High-profile tail succeeds with None.
        let omitted = Bytes::copy_from_slice(&full_wire[..7]);
        let decoded = AvcDecoderConfigurationRecord::decode_exact(omitted.clone()).unwrap();
        assert!(decoded.sps_ext_related.is_none());
        let report_ok = AvcDecoderConfigurationRecord::inspect_bytes(omitted);
        assert!(report_ok.is_ok());
        assert!(report_ok.tree.find_by_path(CHROMA_PATH).is_none());

        // 1..=3 trailing bytes -> enters SpsExtRelated::decode_wire and fails with UnexpectedEof.
        for tail_len in 1..=3 {
            let truncated = Bytes::copy_from_slice(&full_wire[..7 + tail_len]);
            let err = AvcDecoderConfigurationRecord::decode_exact(truncated.clone()).unwrap_err();
            assert!(
                matches!(
                    err,
                    H264CodecError::Wire(WireCodecError::UnexpectedEof { .. })
                ),
                "expected UnexpectedEof for tail_len={tail_len}, got {err:?}"
            );
            let report = AvcDecoderConfigurationRecord::inspect_bytes(truncated);
            assert!(matches!(
                report.parsed,
                Err(H264CodecError::Wire(WireCodecError::UnexpectedEof { .. }))
            ));
            let chroma = report.tree.find_by_path(CHROMA_PATH).unwrap();
            assert_eq!(chroma.value_info(), ChromaFormatIdc::Chroma420.value_info());
            assert!(
                report
                    .tree
                    .nodes
                    .iter()
                    .any(|n| n.status == NodeStatus::Truncated),
                "expected truncated node in syntax tree for tail_len={tail_len}"
            );
        }

        // Encoding sps_ext_related with non-High profile (e.g. Baseline=66, Main=77) is rejected.
        let mut with_ext =
            AvcDecoderConfigurationRecord::decode_exact(Bytes::from_static(full_wire)).unwrap();
        assert!(with_ext.sps_ext_related.is_some());
        for bad_profile in [66u8, 77, 88] {
            with_ext.avc_profile_indication = bad_profile;
            let err = with_ext.encode_to_bytes().unwrap_err();
            assert!(matches!(err, H264CodecError::SyntaxError(_)));
        }
    }

    #[test]
    fn avcc_encode_failure_preserves_caller_buffer_prefix() {
        use bytes::BytesMut;
        use wire_codec::ByteWriter;

        use crate::sps_ext::AuxFormatIdcRelated;

        let full_wire: &[u8] = &[
            0x01, 0x64, 0x00, 0x1f, 0xff, 0xe0, 0x00, // High profile (100), 0 SPS, 0 PPS
            0xfd, 0xf8, 0xf8, 0x00, // 4-byte SpsExtRelated
        ];

        // 1. Profile 66 with sps_ext_related: Some(...) must not leave partial header bytes behind.
        let mut bad_profile_rec =
            AvcDecoderConfigurationRecord::decode_exact(Bytes::from_static(full_wire)).unwrap();
        bad_profile_rec.avc_profile_indication = 66;

        let mut buf = BytesMut::from(&b"prefix"[..]);
        let err = bad_profile_rec
            .encode(&mut ByteWriter::new(&mut buf))
            .unwrap_err();
        assert!(matches!(err, H264CodecError::SyntaxError(_)));
        assert_eq!(&buf[..], b"prefix");

        // 2. Nested NALU / SpsExt failure after valid header + SPS/PPS writes must also roll back completely.
        let sps_ebsp = Bytes::from_static(&[
            0x67, 0x64, 0x00, 0x1f, 0xac, 0xd9, 0x40, 0x50, 0x05, 0xbb, 0x01, 0x10, 0x00, 0x00,
            0x03, 0x00, 0x10, 0x00, 0x00, 0x03, 0x03, 0xc0, 0xf1, 0x83, 0x19, 0x60,
        ]);
        let pps_ebsp = Bytes::from_static(&[0x68, 0xeb, 0xe3, 0xcb, 0x22, 0xc0]);
        let sps = Sps::try_from(&NalUnit::decode_exact(sps_ebsp).unwrap()).unwrap();
        let pps = Pps::try_from((
            ChromaFormatIdc::Chroma420,
            &NalUnit::decode_exact(pps_ebsp).unwrap(),
        ))
        .unwrap();

        let mut bad_ext_rec = AvcDecoderConfigurationRecord::try_from((&sps, &pps)).unwrap();
        let invalid_sps_ext = SpsExt {
            seq_parameter_set_id: 0,
            aux_format_idc: 1,
            aux_format_idc_related: Some(AuxFormatIdcRelated {
                bit_depth_aux_minus8: 9, // out of valid [0, 4] range
                alpha_incr_flag: false,
                alpha_opaque_value: u16::MAX,
                alpha_transparent_value: 0,
            }),
            additional_extension_flag: false,
        };
        bad_ext_rec.sps_ext_related = Some(
            SpsExtRelated::try_new(ChromaFormatIdc::Chroma420, 0, 0, vec![invalid_sps_ext])
                .unwrap(),
        );

        let mut buf2 = BytesMut::from(&b"prefix"[..]);
        assert!(bad_ext_rec.encode(&mut ByteWriter::new(&mut buf2)).is_err());
        assert_eq!(&buf2[..], b"prefix");

        // Also test invalid nested PPS field after SPS has already been encoded.
        let mut bad_pps_rec = AvcDecoderConfigurationRecord::try_from((&sps, &pps)).unwrap();
        bad_pps_rec.picture_parameter_sets[0]
            .parameter_set
            .weighted_bipred_idc = 7; // exceeds 2-bit u(2) field
        let mut buf3 = BytesMut::from(&b"prefix"[..]);
        assert!(bad_pps_rec.encode(&mut ByteWriter::new(&mut buf3)).is_err());
        assert_eq!(&buf3[..], b"prefix");
    }
}
