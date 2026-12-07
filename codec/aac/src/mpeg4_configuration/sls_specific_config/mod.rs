use super::program_config_element::ProgramConfigElement;
pub mod reader;
pub mod writer;
/// @see: Table 12.1 — Syntax of SLSSpecificConfig
#[derive(Debug, Clone)]
pub struct SLSSpecificConfig {
    pub pcm_word_length: u8,    // 3 bits
    pub aac_core_present: bool, // 1 bit
    pub lle_main_stream: bool,  // 1 bit
    pub reserved_bit: bool,     // 1 bit
    pub frame_length: u8,       // 3 bits
    // if !channelConfiguration {
    pub program_config_element: Option<ProgramConfigElement>,
    // }
}
