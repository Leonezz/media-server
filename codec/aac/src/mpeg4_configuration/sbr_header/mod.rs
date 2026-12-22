pub mod reader;
pub mod writer;

/// @see: Table 4.63 – Syntax of sbr_header()
#[derive(Debug, Clone, Copy, PartialEq, Eq, wire_codec::WireSchema)]
pub struct SbrHeader {
    pub bs_amp_res: bool,    // 1 bit
    pub bs_start_freq: u8,   // 4 bits
    pub bs_stop_freq: u8,    // 4 bits
    pub bs_xover_band: u8,   // 3 bits
    pub bs_reserved: u8,     // 2 bits
    bs_header_extra_1: bool, // 1 bit
    bs_header_extra_2: bool, // 1 bit
    // if bs_header_extra_1 {
    pub extra1: Option<BsHeaderExtra1>,
    // }
    // if bs_header_extra_2 {
    pub extra2: Option<BsHeaderExtra2>,
    // }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, wire_codec::WireSchema)]
pub struct BsHeaderExtra1 {
    pub bs_freq_scale: u8,    // 2 bits
    pub bs_alter_scale: bool, // 1 bit
    pub bs_noise_bands: u8,   // 2 bits
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, wire_codec::WireSchema)]
pub struct BsHeaderExtra2 {
    pub bs_limiter_bands: u8,    // 2 bits
    pub bs_limiter_gains: u8,    // 2 bits
    pub bs_interpol_freq: bool,  // 1 bit
    pub bs_smoothing_mode: bool, // 1 bit
}
