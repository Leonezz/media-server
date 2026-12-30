use wire_codec::{BitDecode, BitEncode, BitWrite, MsbBitWriter, RbspBitReader, WireSchema};

use crate::{errors::H264CodecError, nalu::NalUnit, nalu_header::NaluHeader, nalu_type::NALUType};

pub mod reader;
pub mod writer;

wire_codec::value_table! {
    AuxFormatIdc, "h264.aux_format_idc", media_standards::H264_V15, "7.4.2.1.2",
    [
        (Exact(0), Assigned, "No auxiliary pictures", "No access unit contains an auxiliary coded picture."),
        (Exact(1), Assigned, "Alpha", "Multiply primary picture samples by the auxiliary alpha values for blending."),
        (Exact(2), Assigned, "Premultiplied alpha", "Use the primary samples directly when blending with the auxiliary alpha values."),
        (Exact(3), Unspecified, "Unspecified", "One auxiliary picture per access unit with unspecified usage."),
        (Range(4, u64::MAX), Reserved, "Reserved", "One auxiliary picture per access unit reserved for future uses."),
    ]
}

#[derive(Debug, Clone, WireSchema)]
#[wire(spec = media_standards::H264_V15, syntax = "7.3.2.1.2", semantics = "7.4.2.1.2")]
pub struct AuxFormatIdcRelated {
    /// Auxiliary sample bit depth minus eight. Alpha endpoint values use one bit more than the sample depth.
    #[wire(domain = Numeric)]
    pub bit_depth_aux_minus8: u8, // ue(v), in [0, 4]
    /// Controls whether the alpha blending process adds 1 to auxiliary sample values above the lower alpha endpoint.
    #[wire(domain = Flag)]
    pub alpha_incr_flag: bool, // u(1)
    /// Auxiliary sample value representing full opacity, encoded in bit_depth_aux_minus8 + 9 bits.
    #[wire(domain = Numeric)]
    pub alpha_opaque_value: u16, // u(v), v = bit_depth_aux_minus8 + 9
    /// Auxiliary sample value representing full transparency, encoded in bit_depth_aux_minus8 + 9 bits.
    #[wire(domain = Numeric)]
    pub alpha_transparent_value: u16, // u(v), v = bit_depth_aux_minus8 + 9
}

/// Sequence parameter set extension RBSP.
#[derive(Debug, Clone, WireSchema)]
#[wire(spec = media_standards::H264_V15, syntax = "7.3.2.1.2", semantics = "7.4.2.1.2")]
#[wire(name = "h264_sps_ext")]
#[wire_scope(
    rbsp,
    doc = "RBSP bitstream of the sequence parameter set extension after emulation-prevention removal."
)]
pub struct SpsExt {
    /// Identifier of the sequence parameter set extended by this RBSP (0 to 31).
    #[wire(domain = Identifier)]
    pub seq_parameter_set_id: u64, // ue(v)
    /// Auxiliary coded picture format (0 none, 1 alpha, 2 premultiplied alpha, 3 unspecified). Nonzero values include aux_format_idc_related.
    #[wire(values = AuxFormatIdc)]
    pub aux_format_idc: u8, // ue(v), in [0, 3]
    // if( aux_format_idc != 0 ) {
    /// Auxiliary picture bit-depth and alpha endpoint parameters present only when aux_format_idc is nonzero.
    #[wire(domain = Structure)]
    pub aux_format_idc_related: Option<AuxFormatIdcRelated>,
    // }
    /// Reserved extension flag. False indicates no further SPS extension syntax elements follow.
    #[wire(domain = Reserved)]
    pub additional_extension_flag: bool, // u(1)
}

impl SpsExt {
    pub fn try_to_nalu(&self) -> Result<NalUnit, H264CodecError> {
        let mut writer = MsbBitWriter::with_capacity(16);
        self.encode_bits(&mut writer)?;
        writer.write_rbsp_trailing_bits();
        Ok(NalUnit {
            header: NaluHeader {
                forbidden_zero_bit: false,
                nal_ref_idc: 3,
                nal_unit_type: NALUType::SPSExtension,
            },
            body: writer.into_ebsp_bytes(),
        })
    }
}

impl From<&SpsExt> for NalUnit {
    fn from(value: &SpsExt) -> Self {
        value.try_to_nalu().expect("valid SpsExt encoding")
    }
}

impl TryFrom<&NalUnit> for SpsExt {
    type Error = H264CodecError;

    fn try_from(nalu: &NalUnit) -> Result<Self, Self::Error> {
        if nalu.header.nal_unit_type != NALUType::SPSExtension {
            return Err(H264CodecError::UnknownNaluType(
                nalu.header.nal_unit_type.into(),
            ));
        }
        let mut reader = RbspBitReader::new(&nalu.body);
        Self::decode_bits(&mut reader)
    }
}
