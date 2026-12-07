use super::celp_header::{CelpBWSenhHeader, CelpHeader};

pub mod reader;
pub mod writer;
/// @see: Table 3.10 — Syntax of CelpSpecificConfig ()
#[derive(Debug, Clone)]
pub struct CelpSpecificConfig {
    #[allow(unused)]
    is_base_layer: bool, // 1 bit
    // if is_base_layer {
    pub celp_header: Option<CelpHeader>,
    // } else {
    #[allow(unused)]
    is_bws_layer: Option<bool>,
    //   if is_bws_layer {
    pub celp_bwsenh_header: Option<CelpBWSenhHeader>,
    //   } else {
    pub celp_brs_id: Option<u8>, // 2 bits
                                 //   }
                                 //}
}
