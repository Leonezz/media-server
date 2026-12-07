pub mod reader;
pub mod writer;
/// @see: Table 1.49 – Syntax of ErrorProtectionSpecificConfig()
#[derive(Debug, Clone)]
pub struct ErrorProtectionSpecificConfig {
    #[allow(unused)]
    number_of_predefined_set: u8, // 8 bits
    pub interleave_type: u8,              // 2 bits
    pub bit_stuffing: u8,                 // 3 bits
    pub number_of_concatenated_frame: u8, // 3 bits
    pub predefined_sets: Vec<PredefinedSet>,
    pub header_protection: bool,   // 1 bit
    pub header_rate: Option<u8>,   // 5 bits
    pub header_crclen: Option<u8>, // 5 bits
}

#[derive(Debug, Clone)]
pub struct PredefinedSet {
    #[allow(unused)]
    number_of_class: u8, // 6 bis
    pub class: Vec<PredefinedSetClass>,
    #[allow(unused)]
    class_reordered_output: bool, // 1 bit
    pub class_output_order: Option<Vec<u8>>, // 6 bits
}

#[derive(Debug, Clone)]
pub struct PredefinedSetClass {
    pub length_escape: bool,                   // 1 bit
    pub rate_escape: bool,                     // 1 bit
    pub crclen_escape: bool,                   // 1 bit
    pub concatenate_flag: Option<bool>,        // 1 bit
    pub fec_type: u8,                          // 2 bits
    pub termination_switch: Option<bool>,      // 1 bit
    pub interleave_switch: Option<u8>,         // 2 bits
    pub class_optional: bool,                  // 1 bit
    pub number_of_bits_for_length: Option<u8>, // 4 bits
    pub class_length: Option<u16>,             // 16 bits
    pub class_rate_7bits: Option<u8>,          // 7 bits
    pub class_rate_5bits: Option<u8>,          // 5 bits
    pub class_crclen: Option<u8>,              // 5 bits
}
