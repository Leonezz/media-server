use super::{
    audio_specific_config::sampling_frequency_index::SamplingFrequencyIndex,
    celp_header::{
        CelpBWSenhHeader, ExcitationMode, FineRateControl, MPEExciationMode, SampleRateMode,
    },
};
pub mod reader;
pub mod writer;

/// @see: Table 3.24 — Syntax of ER_SC_CelpHeader()
#[derive(Debug, Clone)]
pub struct ErScCelpHeader {
    pub excitation_mode: ExcitationMode,    // 1 bit
    pub sample_rate_mode: SampleRateMode,   // 1 bit
    pub fine_rate_control: FineRateControl, // 1 bit
    pub silence_compression: bool,          // 1 bit
    // if excitation_mode == RPE {
    pub rpe_configuration: Option<u8>, // 3 bits
    // }
    // if excitation_mode == MPE {
    pub excitation_mode_mpe: Option<MPEExciationMode>,
    // }
    pub sampling_frequency_index: SamplingFrequencyIndex,
}

/// @see: Table 3.23 — Syntax of ErrorResilientCelpSpecificConfig ()
#[derive(Debug, Clone)]
pub struct ErrorResilientCelpSpecificConfig {
    pub is_base_layer: bool, // 1 bit
    // if is_base_layer {
    pub er_sc_celp_header: Option<ErScCelpHeader>,
    // } else {
    pub is_bws_layer: Option<bool>, // 1 bit
    //   if is_bws_layer {
    pub celp_bw_senh_header: Option<CelpBWSenhHeader>,
    //   } else {
    pub celp_brs_id: Option<u8>, // 2 bits
                                 //   }
                                 // }
}
