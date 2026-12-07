pub mod reader;
pub mod writer;

/// @see: 10.5.1 Decoder Configuration (DSTSpecificConfig())
#[derive(Debug, Clone)]
pub struct DSTSpecificConfig {
    pub dsddst_coded: bool, // 1 bit
    pub n_channels: u16,    // 14 bits
    pub reserved: bool,     // 1 bit
}
