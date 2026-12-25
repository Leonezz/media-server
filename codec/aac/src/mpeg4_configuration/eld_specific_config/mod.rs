use super::sbr_header::SbrHeader;

pub mod reader;
pub mod writer;

pub(crate) const ELDEXT_TERM: u8 = 0;

/// @see: Table 4.180 – Syntax of ELDSpecificConfig ()
#[derive(Debug, Clone)]
pub struct ELDSpecificConfig {
    pub frame_length_flag: bool,                    // 1 bit
    pub aac_section_data_resilience_flag: bool,     // 1 bit
    pub aac_scalefactor_data_resilience_flag: bool, // 1 bit
    pub aac_spectral_data_resilience_flag: bool,    // 1 bit
    #[allow(unused)]
    ld_sbr_present_flag: bool,  // 1 bit
    pub ld_sbr: Option<LdSbr>,
    pub eld_ext_data: Vec<EldExtData>,
}

impl ELDSpecificConfig {
    /// LD-SBR can double both the output clock and the samples per access unit.
    pub fn sampling_rate_factor(&self) -> u32 {
        if self
            .ld_sbr
            .as_ref()
            .is_some_and(|sbr| sbr.ld_sbr_sampling_rate)
        {
            2
        } else {
            1
        }
    }
}

#[derive(Debug, Clone)]
pub struct EldExtData {
    pub eld_ext_type: u8,    // 4 bits
    pub other_byte: Vec<u8>, // 8 bits
}

#[derive(Debug, Clone)]
pub struct LdSbr {
    pub ld_sbr_sampling_rate: bool, // 1 bit
    pub ld_sbr_crc_flag: bool,      // 1 bit
    pub ld_sbr_header: LdSbrHeader,
}

#[derive(Debug, Clone)]
pub struct LdSbrHeader {
    #[allow(unused)]
    num_sbr_header: usize,
    pub sbr_headers: Vec<SbrHeader>,
}
