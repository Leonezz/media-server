use wire_codec::{InspectLabel, InspectValues, ValueInfo, ValueKey, ValueStatus, ValueTable};

use crate::errors::AACCodecError;

/// MPEG-4 Audio Object Type identifier (ISO/IEC 14496-3 Subpart 1).
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
#[inspect(
    table = "aac.audio_object_type",
    spec = media_standards::ISO_14496_3_2019,
    clause = "Table 1.21"
)]
pub enum AudioObjectType {
    /// Null audio object type.
    NULL = 0,
    /// AAC Main profile.
    AACMain = 1,
    /// AAC Low Complexity profile.
    AACLC = 2,
    /// AAC Scalable Sample Rate profile.
    AACSSR = 3,
    /// AAC Long Term Prediction profile.
    AACLTP = 4,
    /// Spectral Band Replication extension (HE-AAC).
    SBR = 5,
    /// AAC Scalable profile.
    AACScalable = 6,
    /// Transform-domain Weighted Interleave Vector Quantization.
    TwinVQ = 7,
    /// Code Excited Linear Prediction speech coding.
    CELP = 8,
    /// Harmonic Vector eXcitation Coding speech coding.
    HVXC = 9,
    /// Reserved audio object type code.
    #[inspect(range = 10..=11, value = 18, range = 47..=95, status = reserved)]
    Reserved(u8),
    /// Text-To-Speech Interface.
    TTSI = 12,
    /// Structured Audio Main Synthetic.
    MainSynthetic = 13,
    /// Structured Audio Wavetable Synthesis.
    WavetableSynthesis = 14,
    /// Structured Audio General MIDI.
    GeneralMIDI = 15,
    /// Algorithmic Synthesis and Audio FX.
    AlgorithmicSynthesisAndAudioFX = 16,
    /// Error Resilient AAC Low Complexity.
    ERAACLC = 17,
    /// Error Resilient AAC Long Term Prediction.
    ERAACLTP = 19,
    /// Error Resilient AAC Scalable.
    ERAACScalable = 20,
    /// Error Resilient TwinVQ.
    ERTwinVQ = 21,
    /// Error Resilient Bit-Sliced Arithmetic Coding.
    ERBSAC = 22,
    /// Error Resilient AAC Low Delay.
    ERAACLD = 23,
    /// Error Resilient CELP.
    ERCELP = 24,
    /// Error Resilient HVXC.
    ERHVXC = 25,
    /// Error Resilient Harmonic and Individual Lines plus Noise.
    ERHILN = 26,
    /// Error Resilient Parametric coding.
    ERParametric = 27,
    /// SinuSoidal Coding.
    SSC = 28,
    /// Parametric Stereo extension (HE-AAC v2).
    PS = 29,
    /// MPEG Surround spatial audio coding.
    MPEGSurround = 30,
    /// Escape value signalling a 6-bit audioObjectTypeExt offset (32 + ext).
    Escape = 31,
    /// MPEG-1/2 Audio Layer-1.
    Layer1 = 32,
    /// MPEG-1/2 Audio Layer-2.
    Layer2 = 33,
    /// MPEG-1/2 Audio Layer-3.
    Layer3 = 34,
    /// Direct Stream Transfer lossless coding.
    DST = 35,
    /// Audio Lossless Coding.
    ALS = 36,
    /// Scalable Lossless Coding with core.
    SLS = 37,
    /// Scalable Lossless Coding non-core.
    SLSNonCore = 38,
    /// Error Resilient AAC Enhanced Low Delay.
    ERAACELD = 39,
    /// Symbolic Music Representation Simple.
    SMRSimple = 40,
    /// Symbolic Music Representation Main.
    SMRMain = 41,
    /// Unified Speech and Audio Coding.
    USAC = 42,
    /// Spatial Audio Object Coding.
    SAOC = 43,
    /// Low-delay MPEG Surround.
    #[inspect(label = "LD MPEG Surround")]
    LdMpegSurround = 44,
    /// Spatial Audio Object Coding Dialogue Enhancement.
    #[inspect(label = "SAOC-DE")]
    SaocDe = 45,
    /// Audio synchronization.
    #[inspect(label = "Audio Sync")]
    AudioSync = 46,
}

/// Six-bit offset following escape code 31. The object type is 32 plus this value.
pub(super) struct AudioObjectTypeExt;

impl InspectValues for AudioObjectTypeExt {
    const TABLE: &'static ValueTable = &ValueTable::new(
        "aac.audio_object_type_ext",
        AudioObjectType::TABLE.refs,
        &[
            extended(32, "Layer1", "MPEG Audio Layer I."),
            extended(33, "Layer2", "MPEG Audio Layer II."),
            extended(34, "Layer3", "MPEG Audio Layer III."),
            extended(35, "DST", "Direct Stream Transfer."),
            extended(36, "ALS", "Audio Lossless Coding."),
            extended(37, "SLS", "Scalable Lossless Coding with a core."),
            extended(38, "SLSNonCore", "Scalable Lossless Coding without a core."),
            extended(39, "ERAACELD", "Error-resilient Enhanced Low Delay AAC."),
            extended(40, "SMRSimple", "Symbolic Music Representation Simple."),
            extended(41, "SMRMain", "Symbolic Music Representation Main."),
            extended(42, "USAC", "Unified Speech and Audio Coding."),
            extended(43, "SAOC", "Spatial Audio Object Coding."),
            extended(44, "LD MPEG Surround", "Low-delay MPEG Surround."),
            extended(
                45,
                "SAOC-DE",
                "Spatial Audio Object Coding Dialogue Enhancement.",
            ),
            extended(46, "Audio Sync", "Audio synchronization."),
            ValueInfo {
                key: ValueKey::Range(47 - 32, 95 - 32),
                label: "Reserved",
                summary: Some("Reserved extended audio object type."),
                status: ValueStatus::Reserved,
                refs: &[],
            },
        ],
    );
}

const fn extended(aot: u64, label: &'static str, summary: &'static str) -> ValueInfo {
    ValueInfo {
        key: ValueKey::Exact(aot - 32),
        label,
        summary: Some(summary),
        status: ValueStatus::Assigned,
        refs: &[],
    }
}

impl AudioObjectType {
    pub(super) fn check_specific_config(self) -> Result<(), AACCodecError> {
        match self {
            Self::USAC | Self::SAOC | Self::LdMpegSurround | Self::SaocDe | Self::AudioSync => {
                Err(AACCodecError::UnsupportedAudioObjectType(self.into()))
            }
            _ => Ok(()),
        }
    }

    pub(super) const fn has_ep_config(self) -> bool {
        matches!(
            self,
            Self::ERAACLC
                | Self::ERAACLTP
                | Self::ERAACScalable
                | Self::ERTwinVQ
                | Self::ERBSAC
                | Self::ERAACLD
                | Self::ERCELP
                | Self::ERHVXC
                | Self::ERHILN
                | Self::ERParametric
                | Self::ERAACELD
        )
    }

    /// Whether the core object in a parsed ASC is AAC. Explicit SBR and PS
    /// signal extensions and are resolved to their underlying object by ASC.
    pub const fn is_aac_core(self) -> bool {
        matches!(
            self,
            Self::AACMain
                | Self::AACLC
                | Self::AACSSR
                | Self::AACLTP
                | Self::AACScalable
                | Self::ERAACLC
                | Self::ERAACLTP
                | Self::ERAACScalable
                | Self::ERAACLD
                | Self::ERAACELD
        )
    }
}

impl From<AudioObjectType> for u8 {
    fn from(value: AudioObjectType) -> Self {
        match value {
            AudioObjectType::NULL => 0,
            AudioObjectType::AACMain => 1,
            AudioObjectType::AACLC => 2,
            AudioObjectType::AACSSR => 3,
            AudioObjectType::AACLTP => 4,
            AudioObjectType::SBR => 5,
            AudioObjectType::AACScalable => 6,
            AudioObjectType::TwinVQ => 7,
            AudioObjectType::CELP => 8,
            AudioObjectType::HVXC => 9,
            AudioObjectType::Reserved(value) => value,
            AudioObjectType::TTSI => 12,
            AudioObjectType::MainSynthetic => 13,
            AudioObjectType::WavetableSynthesis => 14,
            AudioObjectType::GeneralMIDI => 15,
            AudioObjectType::AlgorithmicSynthesisAndAudioFX => 16,
            AudioObjectType::ERAACLC => 17,
            AudioObjectType::ERAACLTP => 19,
            AudioObjectType::ERAACScalable => 20,
            AudioObjectType::ERTwinVQ => 21,
            AudioObjectType::ERBSAC => 22,
            AudioObjectType::ERAACLD => 23,
            AudioObjectType::ERCELP => 24,
            AudioObjectType::ERHVXC => 25,
            AudioObjectType::ERHILN => 26,
            AudioObjectType::ERParametric => 27,
            AudioObjectType::SSC => 28,
            AudioObjectType::PS => 29,
            AudioObjectType::MPEGSurround => 30,
            AudioObjectType::Escape => 31,
            AudioObjectType::Layer1 => 32,
            AudioObjectType::Layer2 => 33,
            AudioObjectType::Layer3 => 34,
            AudioObjectType::DST => 35,
            AudioObjectType::ALS => 36,
            AudioObjectType::SLS => 37,
            AudioObjectType::SLSNonCore => 38,
            AudioObjectType::ERAACELD => 39,
            AudioObjectType::SMRSimple => 40,
            AudioObjectType::SMRMain => 41,
            AudioObjectType::USAC => 42,
            AudioObjectType::SAOC => 43,
            AudioObjectType::LdMpegSurround => 44,
            AudioObjectType::SaocDe => 45,
            AudioObjectType::AudioSync => 46,
        }
    }
}

impl TryFrom<u8> for AudioObjectType {
    type Error = AACCodecError;
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(AudioObjectType::NULL),
            1 => Ok(AudioObjectType::AACMain),
            2 => Ok(AudioObjectType::AACLC),
            3 => Ok(AudioObjectType::AACSSR),
            4 => Ok(AudioObjectType::AACLTP),
            5 => Ok(AudioObjectType::SBR),
            6 => Ok(AudioObjectType::AACScalable),
            7 => Ok(AudioObjectType::TwinVQ),
            8 => Ok(AudioObjectType::CELP),
            9 => Ok(AudioObjectType::HVXC),
            12 => Ok(AudioObjectType::TTSI),
            13 => Ok(AudioObjectType::MainSynthetic),
            14 => Ok(AudioObjectType::WavetableSynthesis),
            15 => Ok(AudioObjectType::GeneralMIDI),
            16 => Ok(AudioObjectType::AlgorithmicSynthesisAndAudioFX),
            17 => Ok(AudioObjectType::ERAACLC),
            19 => Ok(AudioObjectType::ERAACLTP),
            20 => Ok(AudioObjectType::ERAACScalable),
            21 => Ok(AudioObjectType::ERTwinVQ),
            22 => Ok(AudioObjectType::ERBSAC),
            23 => Ok(AudioObjectType::ERAACLD),
            24 => Ok(AudioObjectType::ERCELP),
            25 => Ok(AudioObjectType::ERHVXC),
            26 => Ok(AudioObjectType::ERHILN),
            27 => Ok(AudioObjectType::ERParametric),
            28 => Ok(AudioObjectType::SSC),
            29 => Ok(AudioObjectType::PS),
            30 => Ok(AudioObjectType::MPEGSurround),
            31 => Ok(AudioObjectType::Escape),
            32 => Ok(AudioObjectType::Layer1),
            33 => Ok(AudioObjectType::Layer2),
            34 => Ok(AudioObjectType::Layer3),
            35 => Ok(AudioObjectType::DST),
            36 => Ok(AudioObjectType::ALS),
            37 => Ok(AudioObjectType::SLS),
            38 => Ok(AudioObjectType::SLSNonCore),
            39 => Ok(AudioObjectType::ERAACELD),
            40 => Ok(AudioObjectType::SMRSimple),
            41 => Ok(AudioObjectType::SMRMain),
            42 => Ok(AudioObjectType::USAC),
            43 => Ok(AudioObjectType::SAOC),
            44 => Ok(AudioObjectType::LdMpegSurround),
            45 => Ok(AudioObjectType::SaocDe),
            46 => Ok(AudioObjectType::AudioSync),
            10..=11 | 18 | 47..=95 => Ok(AudioObjectType::Reserved(value)),
            _ => Err(AACCodecError::UnknownAACObjectTypeId(value)),
        }
    }
}
