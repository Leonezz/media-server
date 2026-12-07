pub mod reader;
pub mod writer;
/// @see: Table 8.1 — Syntax of SSCSpecificConfig()
#[derive(Debug, Clone)]
pub struct SSCSpecificConfig {
    pub decoder_level: u8,    // 2 bits
    pub update_rate: u8,      // 4 bits
    pub synthesis_method: u8, // 2 bits
    pub mode_ext: Option<u8>, // 2 bits
    pub reserved: Option<u8>, // 2 bits
}
