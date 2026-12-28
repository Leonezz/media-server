//! Codec names shared by decoder configurations and lightweight media facts.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioCodecCommon {
    LinearPCM,
    ADPCM,
    MP3,
    LinearPCMLittleEndian,
    NellyMoser16KHZ,
    NellyMoser8KHZ,
    NellyMoser,
    G711ALawLogarithmicPCM,  // reserved
    G711MULawLogarithmicPCM, // reserved
    AAC,
    Speex,
    MP38KHZ,
    DeviceSpecific,
    AC3,
    EAC3,
    G722,
    OPUS,
    FLAC,
}

impl AudioCodecCommon {
    pub fn get_codec_name(&self) -> &'static str {
        match self {
            Self::LinearPCM => "LinearPCM",
            Self::ADPCM => "ADPCM",
            Self::MP3 => "MP3",
            Self::LinearPCMLittleEndian => "LinearPCMLittleEndian",
            Self::NellyMoser16KHZ => "NellyMoser16KHZ",
            Self::NellyMoser8KHZ => "NellyMoser8KHZ",
            Self::NellyMoser => "NellyMoser",
            Self::G711ALawLogarithmicPCM => "G711ALawLogarithmicPCM",
            Self::G711MULawLogarithmicPCM => "G711MULawLogarithmicPCM",
            Self::AAC => "AAC",
            Self::Speex => "Speex",
            Self::MP38KHZ => "MP38KHZ",
            Self::DeviceSpecific => "DeviceSpecific",
            Self::AC3 => "AC3",
            Self::EAC3 => "EAC3",
            Self::G722 => "G722",
            Self::OPUS => "OPUS",
            Self::FLAC => "FLAC",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VideoCodecCommon {
    SorensonH263,
    ScreenVideo,
    On2VP6,
    On2VP6WithAlpha,
    ScreenVideoV2,
    AVC,
    HEVC,
    VP8,
    VP9,
    AV1,
    VVC,
    AV2,
}

impl VideoCodecCommon {
    pub fn get_codec_name(&self) -> &'static str {
        match self {
            Self::SorensonH263 => "SorensonH263",
            Self::ScreenVideo => "ScreenVideo",
            Self::On2VP6 => "On2VP6",
            Self::On2VP6WithAlpha => "On2VP6WithAlpha",
            Self::ScreenVideoV2 => "ScreenVideoV2",
            Self::AVC => "AVC",
            Self::HEVC => "HEVC",
            Self::VP8 => "VP8",
            Self::VP9 => "VP9",
            Self::AV1 => "AV1",
            Self::VVC => "VVC",
            Self::AV2 => "AV2",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::AudioCodecCommon;

    #[test]
    fn g711_names_distinguish_a_law_and_mu_law() {
        assert_eq!(
            AudioCodecCommon::G711ALawLogarithmicPCM.get_codec_name(),
            "G711ALawLogarithmicPCM"
        );
        assert_eq!(
            AudioCodecCommon::G711MULawLogarithmicPCM.get_codec_name(),
            "G711MULawLogarithmicPCM"
        );
    }
}
