pub mod adts;
pub mod errors;
pub mod mpeg4_configuration;

#[cfg(test)]
mod tests {
    use crate::mpeg4_configuration::audio_specific_config::{
        AudioSpecificConfig, audio_object_type::AudioObjectType,
        sampling_frequency_index::SamplingFrequencyIndex,
    };

    #[test]
    fn test_aac_lc_48khz_stereo_roundtrip() {
        // AAC-LC (2 = 00010), 48kHz (3 = 0011), stereo (2 = 0010), GASpecificConfig(000) -> 0x11 0x90
        let raw = [0x11u8, 0x90];
        let asc = AudioSpecificConfig::parse(&raw).unwrap();
        assert_eq!(asc.audio_object_type, AudioObjectType::AACLC);
        assert_eq!(asc.sampling_frequency_index, SamplingFrequencyIndex::F48000);
        assert_eq!(asc.channel_configuration, 2);
        assert_eq!(&asc.to_bytes().unwrap()[..], &raw[..]);
    }

    #[test]
    fn test_he_aac_sbr_explicit_signaling_roundtrip() {
        // Explicit SBR (AOT=5 -> 00101), core sfi=24kHz (6 -> 0110), ch=2 (0010),
        // ext sfi=48kHz (3 -> 0011), inner AOT=AAC-LC (2 -> 00010), GA(000) + align(0) -> 24 bits (3 bytes)
        // Bits: 00101_011 | 0_0010_001 | 1_00010_000 | 0 -> 25 bits -> 4 bytes:
        // [0b0010_1011, 0b0001_0001, 0b1000_1000, 0b0000_0000] = [0x2B, 0x11, 0x88, 0x00]
        let raw = [0x2Bu8, 0x11, 0x88, 0x00];
        let asc = AudioSpecificConfig::parse(&raw).unwrap();
        assert_eq!(asc.extension_audio_object_type, AudioObjectType::SBR);
        assert_eq!(asc.audio_object_type, AudioObjectType::AACLC);
        assert_eq!(
            asc.extension_sampling_frequency_index,
            Some(SamplingFrequencyIndex::F48000)
        );
        assert_eq!(&asc.to_bytes().unwrap()[..], &raw[..]);
    }
}
