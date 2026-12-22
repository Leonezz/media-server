use crate::errors::AACCodecError;

use super::audio_specific_config::sampling_frequency_index::SamplingFrequencyIndex;
pub mod reader;
pub mod writer;
#[repr(u8)]
#[derive(Debug, Clone, Copy)]
pub enum ObjectType {
    AACMain = 0,
    AACLC = 1,
    AACSSR = 2,
    AACLTP = 3,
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

#[derive(Debug, Clone, Copy, wire_codec::WireSchema)]
pub struct ChannelElement {
    pub is_cpe: bool,   // 1 bit
    pub tag_select: u8, // 4 bits
}

#[derive(Debug, Clone, Copy, wire_codec::WireSchema)]
pub struct ValidCCElement {
    pub is_ind_sw: bool, // 1 bit
    pub tag_select: u8,  // 4 bits
}

#[derive(Debug, Clone, Copy, wire_codec::WireSchema)]
pub struct MatrixMixdownIdx {
    pub matrix_mixdown_idx: u8,       // 2 bits
    pub pseudo_surround_enable: bool, // 1 bit
}

/// @see: 4.4.1.1 Program config element
/// Table 4.2 – Syntax of program_config_element()
#[derive(Debug, Clone, wire_codec::WireSchema)]
#[wire_transient(num_front_channel_elements)]
#[wire_transient(num_side_channel_elements)]
#[wire_transient(num_back_channel_elements)]
#[wire_transient(num_lfe_channel_elements)]
#[wire_transient(num_assoc_data_elements)]
#[wire_transient(num_valid_cc_elements)]
#[wire_transient(mono_mixdown_present)]
#[wire_transient(stereo_mixdown_present)]
#[wire_transient(matrix_mixdown_idx_present)]
#[wire_transient(comment_field_bytes)]
#[wire_transient(byte_alignment, binary)]
#[wire_transient(tag_select)]
#[wire_transient(comment_byte, hex)]
pub struct ProgramConfigElement {
    pub element_instance_tag: u8,                         // 4 bits
    pub object_type: ObjectType,                          // 2 bits
    pub sampling_frequency_index: SamplingFrequencyIndex, // 4 bits
    /// if mono_mixdown_present {
    pub mono_mixdown_element_number: Option<u8>, // 4 bits
    /// }
    /// if stereo_mixdown_present {
    pub stereo_mixdown_element_number: Option<u8>, // 4 bits
    /// }
    /// if matrix_mixdown_idx_present {
    pub matrix_mix_down_idx: Option<MatrixMixdownIdx>,
    /// }
    pub front_channel_elements: Vec<ChannelElement>,
    pub side_channel_elements: Vec<ChannelElement>,
    pub back_channel_elements: Vec<ChannelElement>,
    pub lfe_element_tag_select: Vec<u8>,        // 4 bits
    pub assoc_data_element_tag_select: Vec<u8>, // 4 bits
    pub valid_cc_elements: Vec<ValidCCElement>,
    // byte_alignment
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
