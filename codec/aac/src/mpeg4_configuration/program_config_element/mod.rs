use crate::errors::AACCodecError;

use super::{AacVersion, audio_specific_config::sampling_frequency_index::SamplingFrequencyIndex};
pub mod reader;
pub mod writer;
/// 2-bit AAC object type code in program_config_element() (audioObjectType minus 1).
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, wire_codec::InspectLabel)]
#[inspect(
    table = "aac.pce_object_type",
    spec = media_standards::ISO_14496_3_2019,
    clause = "4.5.1"
)]
pub enum ObjectType {
    /// AAC Main profile (AOT 1 minus 1).
    AACMain = 0,
    /// AAC Low Complexity profile (AOT 2 minus 1).
    AACLC = 1,
    /// AAC Scalable Sample Rate profile (AOT 3 minus 1).
    AACSSR = 2,
    /// AAC Long Term Prediction profile (AOT 4 minus 1).
    AACLTP = 3,
}

impl ObjectType {
    /// ISO/IEC 13818-7 Table 11 and ISO/IEC 14496-3 Table 1.A.11.
    /// Both an ADTS header and its PCE use the enclosing MPEG version.
    pub(crate) fn from_profile(code: u8, version: AacVersion) -> Result<Self, AACCodecError> {
        let object = Self::try_from(code)?;
        if version == AacVersion::Mpeg2 && object == Self::AACLTP {
            return Err(AACCodecError::InvalidSyntax("reserved MPEG-2 AAC profile"));
        }
        Ok(object)
    }

    /// ISO/IEC 14496-3 §4.6.7.4.3. This constraint applies to the
    /// profile even when a particular block does not signal prediction.
    pub(crate) fn check_coupling(self, independent: bool) -> Result<(), AACCodecError> {
        if self == Self::AACLTP && !independent {
            return Err(AACCodecError::InvalidSyntax(
                "dependent coupling in AAC LTP",
            ));
        }
        Ok(())
    }
}

impl From<ObjectType> for u8 {
    fn from(value: ObjectType) -> Self {
        match value {
            ObjectType::AACMain => 0,
            ObjectType::AACLC => 1,
            ObjectType::AACSSR => 2,
            ObjectType::AACLTP => 3,
        }
    }
}

impl TryFrom<u8> for ObjectType {
    type Error = AACCodecError;
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Self::AACMain),
            1 => Ok(Self::AACLC),
            2 => Ok(Self::AACSSR),
            3 => Ok(Self::AACLTP),
            _ => Err(AACCodecError::UnknownObjectType(value)),
        }
    }
}

/// One front, side, or back channel element reference in program_config_element().
#[derive(Debug, Clone, Copy, wire_codec::WireSchema)]
#[wire(
    spec = media_standards::ISO_14496_3_2019,
    syntax = "4.4.1.1",
    semantics = "4.5.1"
)]
pub struct ChannelElement {
    /// 1 when this element is a channel_pair_element (CPE), 0 when a single_channel_element (SCE).
    pub is_cpe: bool, // 1 bit
    /// 4-bit element_instance_tag of the referenced SCE or CPE.
    pub tag_select: u8, // 4 bits
}

/// One valid coupling channel element declaration in program_config_element().
#[derive(Debug, Clone, Copy, wire_codec::WireSchema)]
#[wire(
    spec = media_standards::ISO_14496_3_2019,
    syntax = "4.4.1.1",
    semantics = "4.5.1"
)]
pub struct ValidCCElement {
    /// 1 when the declared coupling channel element is independently switched (time-domain), 0 when dependently switched.
    pub is_ind_sw: bool, // 1 bit
    /// 4-bit element_instance_tag of the declared coupling_channel_element (CCE).
    pub tag_select: u8, // 4 bits
}

/// 5-channel to 2-channel matrix mixdown parameters in program_config_element().
#[derive(Debug, Clone, Copy, wire_codec::WireSchema)]
#[wire(
    spec = media_standards::ISO_14496_3_2019,
    syntax = "4.4.1.1",
    semantics = "4.5.1"
)]
pub struct MatrixMixdownIdx {
    /// 2-bit index selecting the surround-to-stereo downmix attenuation coefficient.
    pub matrix_mixdown_idx: u8, // 2 bits
    /// 1-bit flag permitting matrix-encoded pseudo-surround downmix.
    pub pseudo_surround_enable: bool, // 1 bit
}

/// Program configuration element (program_config_element()) declaring speaker routing and metadata.
#[derive(Debug, Clone, wire_codec::WireSchema)]
#[wire(
    spec = media_standards::ISO_14496_3_2019,
    syntax = "4.4.1.1",
    semantics = "4.5.1"
)]
#[wire_transient(
    num_front_channel_elements,
    doc = "4-bit count of front SCE/CPE channel elements."
)]
#[wire_transient(
    num_side_channel_elements,
    doc = "4-bit count of side SCE/CPE channel elements."
)]
#[wire_transient(
    num_back_channel_elements,
    doc = "4-bit count of back SCE/CPE channel elements."
)]
#[wire_transient(num_lfe_channel_elements, doc = "2-bit count of LFE channel elements.")]
#[wire_transient(
    num_assoc_data_elements,
    doc = "3-bit count of associated data stream elements (DSE)."
)]
#[wire_transient(
    num_valid_cc_elements,
    reference(spec = media_standards::ISO_13818_7_2004, clause = "7.1.3", role = constraint),
    note = "Must be zero in MPEG-2 AAC SSR.",
    doc = "4-bit count of valid coupling channel elements (CCE)."
)]
#[wire_transient(
    mono_mixdown_present,
    reference(spec = media_standards::ISO_13818_7_2004, clause = "7.1.3", role = constraint),
    note = "Must be zero in MPEG-2 AAC SSR.",
    doc = "1-bit flag indicating a dedicated mono mixdown SCE is signalled."
)]
#[wire_transient(
    stereo_mixdown_present,
    reference(spec = media_standards::ISO_13818_7_2004, clause = "7.1.3", role = constraint),
    note = "Must be zero in MPEG-2 AAC SSR.",
    doc = "1-bit flag indicating a dedicated stereo mixdown CPE is signalled."
)]
#[wire_transient(
    matrix_mixdown_idx_present,
    doc = "1-bit flag indicating matrix mixdown parameters follow."
)]
#[wire_transient(
    comment_field_bytes,
    unit = "bytes",
    doc = "8-bit byte length of the trailing comment_field_data."
)]
#[wire_transient(
    byte_alignment,
    binary,
    doc = "Zero-to-seven padding bits aligning the PCE to a byte boundary before comment_field_bytes."
)]
#[wire_transient(
    tag_select,
    doc = "4-bit element_instance_tag of an LFE or associated data element."
)]
#[wire_transient(comment_byte, hex, doc = "One 8-bit byte of the PCE comment field.")]
pub struct ProgramConfigElement {
    /// 4-bit instance tag identifying this program configuration.
    pub element_instance_tag: u8, // 4 bits
    /// 2-bit AAC object type code (profile / audioObjectType minus 1).
    #[wire(values = ObjectType)]
    pub object_type: ObjectType, // 2 bits
    /// 4-bit sampling frequency index for this program.
    #[wire(values = SamplingFrequencyIndex)]
    pub sampling_frequency_index: SamplingFrequencyIndex, // 4 bits
    // if mono_mixdown_present {
    /// 4-bit element_instance_tag of the SCE carrying the mono mixdown.
    pub mono_mixdown_element_number: Option<u8>, // 4 bits
    // }
    // if stereo_mixdown_present {
    /// 4-bit element_instance_tag of the CPE carrying the stereo mixdown.
    pub stereo_mixdown_element_number: Option<u8>, // 4 bits
    // }
    // if matrix_mixdown_idx_present {
    /// Optional 3-bit matrix mixdown coefficient index and pseudo-surround flag.
    pub matrix_mix_down_idx: Option<MatrixMixdownIdx>,
    // }
    /// Ordered front speaker SCE/CPE declarations.
    pub front_channel_elements: Vec<ChannelElement>,
    /// Ordered side speaker SCE/CPE declarations.
    pub side_channel_elements: Vec<ChannelElement>,
    /// Ordered back speaker SCE/CPE declarations.
    pub back_channel_elements: Vec<ChannelElement>,
    /// Ordered 4-bit tags of LFE channel elements.
    pub lfe_element_tag_select: Vec<u8>, // 4 bits
    /// Ordered 4-bit tags of associated data stream elements.
    pub assoc_data_element_tag_select: Vec<u8>, // 4 bits
    /// Ordered declarations of valid coupling channel elements.
    pub valid_cc_elements: Vec<ValidCCElement>,
    // byte_alignment
    /// Free-form comment bytes of length comment_field_bytes.
    pub comment_field_data: Vec<u8>, // 8 bits
}

impl ProgramConfigElement {
    /// Count only the output elements. Coupling, ancillary data and
    /// mixdown selections do not create extra channels.
    pub(super) fn channels(&self) -> Option<u8> {
        let lfe = u8::try_from(self.lfe_element_tag_select.len()).ok()?;
        self.front_channel_elements
            .iter()
            .chain(&self.side_channel_elements)
            .chain(&self.back_channel_elements)
            .try_fold(lfe, |count, element| {
                count.checked_add(if element.is_cpe { 2 } else { 1 })
            })
            .filter(|&count| count > 0)
    }
}
