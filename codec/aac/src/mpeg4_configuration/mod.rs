pub mod als_specific_config;
pub mod audio_specific_config;
pub mod celp_header;
pub mod celp_specific_config;
pub mod dst_specific_config;
pub mod eld_specific_config;
pub mod error_protection_specific_config;
pub mod error_resilient_celp_specific_config;
pub mod error_resilient_hvxc_specific_config;
pub mod ga_specific_config;
pub mod hvxc_specific_config;
pub mod program_config_element;
pub mod sbr_header;
pub mod sls_specific_config;
pub mod ssc_specific_config;
pub mod structured_audio_specific_config;
pub mod tts_specific_config;
pub mod usac_specific_config;

/// Raw blocks use the version of the enclosing configuration. Only ADTS
/// explicitly selects MPEG-2. An MPEG-4 AudioSpecificConfig implies MPEG-4.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum AacVersion {
    Mpeg2,
    Mpeg4,
}
