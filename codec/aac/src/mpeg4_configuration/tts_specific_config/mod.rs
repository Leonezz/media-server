pub mod reader;
pub mod writer;
/// @see: 6.4.1 MPEG-4 audio TTSSpecificConfig
pub type TTSSpecificConfig = TTSSequence;

/// Table 6.1 — Syntax of TTS_Sequence()
#[derive(Debug, Clone)]
pub struct TTSSequence {
    pub tts_sequence_id: u8,      // 5 bits
    pub language_code: u32,       // 18 bits
    pub gender_enable: bool,      // 1 bit
    pub age_enable: bool,         // 1 bit
    pub speech_rate_enable: bool, // 1 bit
    pub prosody_enable: bool,     // 1 bit
    pub video_enable: bool,       // 1 bit
    pub lip_shape_enable: bool,   // 1 bit
    pub trick_mode_enable: bool,  // 1 bit
}
