use wire_codec::WireSchema;

use super::program_config_element::ProgramConfigElement;
pub mod reader;
pub mod writer;
#[derive(Debug, Clone, WireSchema)]
pub struct GAExtension {
    pub num_of_sub_frame: Option<u8>,                       // 5 bits
    pub layer_length: Option<u16>,                          // 11 bits
    pub aac_section_data_resilience_flag: Option<bool>,     // 1 bit
    pub aac_scalefactor_data_resilience_flag: Option<bool>, // 1 bit
    pub aac_spectral_data_resilience_flag: Option<bool>,    // 1 bit
    pub extension_flag3: bool,
    // if extension_flag3 {
    // tbd
    //}
}

#[derive(Debug, Clone, WireSchema)]
#[wire(name = "aac_ga_specific_config")]
pub struct GASpecificConfig {
    pub frame_length_flag: bool,     // 1 bit
    pub depends_on_core_coder: bool, // 1 bit
    // if depends_on_core_coder {
    pub core_coder_delay: Option<u16>, // 14 bits
    // }
    #[allow(unused)]
    extension_flag: bool, // 1 bit
    pub program_config_element: Option<ProgramConfigElement>,
    pub layer_nr: Option<u8>, // 3 bits
    // if extension_flag {
    pub extension: Option<GAExtension>,
    // }
}

impl GASpecificConfig {
    /// Long transform length for the AAC core profiles that use 1024/960.
    pub(crate) const fn aac_core_samples(&self) -> u32 {
        if self.frame_length_flag { 960 } else { 1024 }
    }
}
