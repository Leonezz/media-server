use wire_codec::WireSchema;

use super::{
    audio_specific_config::audio_object_type::AudioObjectType,
    program_config_element::ProgramConfigElement,
};
use crate::errors::AACCodecError;
pub mod reader;
pub mod writer;
/// Optional extension tail of GASpecificConfig() for ER-BSAC and error-resilient AAC object types.
#[derive(Debug, Clone, WireSchema)]
#[wire(
    spec = media_standards::ISO_14496_3_2019,
    syntax = "4.4.1",
    semantics = "4.5.1"
)]
pub struct GAExtension {
    /// 5-bit number of BSAC sub-frames per access unit minus 1 (ER BSAC, AOT 22).
    pub num_of_sub_frame: Option<u8>, // 5 bits
    /// 11-bit base-layer length in bytes for ER BSAC (AOT 22).
    #[wire(unit = "bytes")]
    pub layer_length: Option<u16>, // 11 bits
    /// 1-bit flag enabling Virtual Codebooks (VCB11) for section data resilience in ER AAC.
    pub aac_section_data_resilience_flag: Option<bool>, // 1 bit
    /// 1-bit flag enabling Reversible Variable Length Coding (RVLC) for scalefactors in ER AAC.
    pub aac_scalefactor_data_resilience_flag: Option<bool>, // 1 bit
    /// 1-bit flag enabling Huffman Codeword Reordering (HCR) for spectral data in ER AAC.
    pub aac_spectral_data_resilience_flag: Option<bool>, // 1 bit
    /// 1-bit future extension flag (extensionFlag3).
    #[wire(
        constraint = "4.4.1",
        note = "Must be 0; value 1 is reserved/TBD in ISO/IEC 14496-3."
    )]
    pub extension_flag3: bool,
    // if extension_flag3 {
    // tbd
    //}
}

/// General Audio decoder configuration (GASpecificConfig()).
#[derive(Debug, Clone, WireSchema)]
#[wire(
    name = "aac_ga_specific_config",
    spec = media_standards::ISO_14496_3_2019,
    syntax = "4.4.1",
    semantics = "4.5.1"
)]
pub struct GASpecificConfig {
    /// 1-bit selector for the core transform frame length.
    #[wire(
        constraint = "4.5.1",
        note = "0 selects 1024 samples per core frame (512 for AAC-LD), 1 selects 960 (480 for AAC-LD). AAC SSR requires 0."
    )]
    pub frame_length_flag: bool, // 1 bit
    /// 1-bit flag indicating this scalable AAC layer depends on an underlying core coder.
    pub depends_on_core_coder: bool, // 1 bit
    // if depends_on_core_coder {
    /// 14-bit core coder delay in samples, present when depends_on_core_coder is 1.
    #[wire(unit = "samples")]
    pub core_coder_delay: Option<u16>, // 14 bits
    // }
    /// 1-bit flag indicating presence of the GA extension fields (0 for standard non-ER AAC).
    extension_flag: bool, // 1 bit
    /// Embedded program_config_element() defining channel layout when channelConfiguration is 0.
    #[wire(clause = "4.4.1.1")]
    pub program_config_element: Option<ProgramConfigElement>,
    /// 3-bit scalable layer index present for AAC Scalable (AOT 6) and ER AAC Scalable (AOT 20).
    pub layer_nr: Option<u8>, // 3 bits
    // if extension_flag {
    /// Optional GA extension fields present when extension_flag is 1.
    pub extension: Option<GAExtension>,
    // }
}

impl GASpecificConfig {
    pub(crate) fn has_extension(&self) -> bool {
        self.extension_flag || self.extension.is_some()
    }

    pub(crate) fn check_frame_length(
        aot: AudioObjectType,
        short: bool,
    ) -> Result<(), AACCodecError> {
        if short && aot == AudioObjectType::AACSSR {
            return Err(AACCodecError::InvalidSyntax(
                "AAC SSR requires frameLengthFlag = 0",
            ));
        }
        Ok(())
    }

    /// Long transform length for the AAC core profiles that use 1024/960.
    pub(crate) const fn aac_core_samples(&self) -> u32 {
        if self.frame_length_flag { 960 } else { 1024 }
    }
}
