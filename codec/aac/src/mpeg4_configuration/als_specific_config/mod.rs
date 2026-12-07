pub mod reader;
pub mod writer;
#[derive(Debug, Clone)]
pub struct AuxData {
    pub aux_size: u32,     // 32 bits
    pub aux_data: Vec<u8>, // 8 bits
}

/// @see: Table 11.1 — Syntax of ALSSpecificConfig and Table 11.9 — Elements of ALSSpecificConfig
#[derive(Debug, Clone)]
pub struct ALSSpecificConfig {
    pub als_id: u32,                // 32 bits
    pub samp_freq: u32,             // 32 bits
    pub samples: u32,               // 32 bits
    pub channels: u16,              // 16 bits
    pub file_type: u8,              // 3 bits
    pub resolution: u8,             // 3 bits
    pub floating: bool,             // 1 bit
    pub msb_first: bool,            // 1 bit
    pub frame_length: u16,          // 16 bits
    pub random_access: u8,          // 8 bits
    pub ra_flag: u8,                // 2 bits
    pub adapt_order: bool,          // 1 bit
    pub coef_table: u8,             // 2 bits
    pub long_term_prediction: bool, // 1 bit
    pub max_order: u16,             // 10 bits
    pub block_switching: u8,        // 2 bits
    pub bgmc_mode: bool,            // 1 bit
    pub sb_part: bool,              // 1 bit
    pub joint_stereo: bool,         // 1 bit
    pub mc_coding: bool,            // 1 bit
    pub chan_config: bool,          // 1 bit
    pub chan_sort: bool,            // 1 bit
    pub crc_enabled: bool,          // 1 bit
    pub rlslms: bool,               // 1 bit
    pub reserved: u8,               // 5 bits
    pub aux_data_enabled: bool,     // 1 bit
    // if chan_config {
    pub chan_config_info: Option<u16>, // 16 bits
    // }
    pub chan_pos: Option<Vec<u16>>, // ceil[log2(channels+1)] = 1..16 bits
    #[allow(unused)]
    byte_align: u8, // 0..7 bits, relative to the start of ALSSpecificConfig
    pub header_size: u32,           // 32 bits
    pub trailer_size: u32,          // 32 bits
    pub orig_header: Vec<u8>,       // 8 bits
    pub orig_trailer: Vec<u8>,      // 8 bits
    // if crc_enabled {
    pub crc: Option<u32>, // 32 bits
    // }
    pub ra_unit_size: Option<Vec<u32>>, // 32 bits
    // if aux_data_enabled {
    pub aux_data: Option<AuxData>,
    // }
}
