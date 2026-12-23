use wire_codec::{BitDecode, BitEncode, BitWrite, MsbBitWriter, RbspBitReader, WireSchema};

use crate::{errors::H264CodecError, nalu::NalUnit, nalu_header::NaluHeader, nalu_type::NALUType};

pub mod reader;
pub mod writer;

#[derive(Debug, Clone, WireSchema)]
#[wire(spec = media_standards::H264_V15, syntax = "7.3.2.1.2", semantics = "7.4.2.1.2")]
pub struct AuxFormatIdcRelated {
    pub bit_depth_aux_minus8: u8,     // ue(v), in [0, 4]
    pub alpha_incr_flag: bool,        // u(1)
    pub alpha_opaque_value: u16,      // u(v), v = bit_depth_aux_minus8 + 9
    pub alpha_transparent_value: u16, // u(v), v = bit_depth_aux_minus8 + 9
}

/// Sequence parameter set extension RBSP.
#[derive(Debug, Clone, WireSchema)]
#[wire(spec = media_standards::H264_V15, syntax = "7.3.2.1.2", semantics = "7.4.2.1.2")]
#[wire(name = "h264_sps_ext")]
#[wire_scope(rbsp)]
pub struct SpsExt {
    pub seq_parameter_set_id: u64, // ue(v)
    pub aux_format_idc: u8,        // ue(v), in [0, 3]
    // if( aux_format_idc != 0 ) {
    pub aux_format_idc_related: Option<AuxFormatIdcRelated>,
    // }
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
