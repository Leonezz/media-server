use wire_codec::InspectLabel;

use crate::errors::AACCodecError;

/// 4-bit AAC sampling frequency index (0x0..=0xC standard rates, 0xD..=0xE reserved, 0xF explicit escape).
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
#[inspect(
    table = "aac.sampling_frequency_index",
    spec = media_standards::ISO_14496_3_2019,
    clause = "Table 1.22"
)]
pub enum SamplingFrequencyIndex {
    /// 96 000 Hz.
    #[inspect(label = "96000 Hz")]
    F96000 = 0x0,
    /// 88 200 Hz.
    #[inspect(label = "88200 Hz")]
    F88200 = 0x1,
    /// 64 000 Hz.
    #[inspect(label = "64000 Hz")]
    F64000 = 0x2,
    /// 48 000 Hz.
    #[inspect(label = "48000 Hz")]
    F48000 = 0x3,
    /// 44 100 Hz.
    #[inspect(label = "44100 Hz")]
    F44100 = 0x4,
    /// 32 000 Hz.
    #[inspect(label = "32000 Hz")]
    F32000 = 0x5,
    /// 24 000 Hz.
    #[inspect(label = "24000 Hz")]
    F24000 = 0x6,
    /// 22 050 Hz.
    #[inspect(label = "22050 Hz")]
    F22050 = 0x7,
    /// 16 000 Hz.
    #[inspect(label = "16000 Hz")]
    F16000 = 0x8,
    /// 12 000 Hz.
    #[inspect(label = "12000 Hz")]
    F12000 = 0x9,
    /// 11 025 Hz.
    #[inspect(label = "11025 Hz")]
    F11025 = 0xa,
    /// 8 000 Hz.
    #[inspect(label = "8000 Hz")]
    F8000 = 0xb,
    /// 7 350 Hz.
    #[inspect(label = "7350 Hz")]
    F7350 = 0xc,
    /// Reserved sampling frequency index (0xD or 0xE).
    #[inspect(range = 0xd..=0xe, status = reserved)]
    Reserved(u8), // 0xd, 0xe
    /// Escape value indicating an explicit 24-bit samplingFrequency follows.
    Escape = 0xf,
}

impl SamplingFrequencyIndex {
    pub(crate) fn resolve(self, explicit: Option<u32>) -> Option<u32> {
        match self {
            Self::Escape => explicit.filter(|&hz| (1..=0x00ff_ffff).contains(&hz)),
            index => index.get_sampling_frequency(),
        }
    }

    pub fn get_sampling_frequency(&self) -> Option<u32> {
        match self {
            SamplingFrequencyIndex::F96000 => Some(96000),
            SamplingFrequencyIndex::F88200 => Some(88200),
            SamplingFrequencyIndex::F64000 => Some(64000),
            SamplingFrequencyIndex::F48000 => Some(48000),
            SamplingFrequencyIndex::F44100 => Some(44100),
            SamplingFrequencyIndex::F32000 => Some(32000),
            SamplingFrequencyIndex::F24000 => Some(24000),
            SamplingFrequencyIndex::F22050 => Some(22050),
            SamplingFrequencyIndex::F16000 => Some(16000),
            SamplingFrequencyIndex::F12000 => Some(12000),
            SamplingFrequencyIndex::F11025 => Some(11025),
            SamplingFrequencyIndex::F8000 => Some(8000),
            SamplingFrequencyIndex::F7350 => Some(7350),
            SamplingFrequencyIndex::Reserved(_) | SamplingFrequencyIndex::Escape => None,
        }
    }

    pub fn get_sampling_frequency_index(frequency: u32) -> Option<Self> {
        match frequency {
            96000 => Some(SamplingFrequencyIndex::F96000),
            88200 => Some(SamplingFrequencyIndex::F88200),
            64000 => Some(SamplingFrequencyIndex::F64000),
            48000 => Some(SamplingFrequencyIndex::F48000),
            44100 => Some(SamplingFrequencyIndex::F44100),
            32000 => Some(SamplingFrequencyIndex::F32000),
            24000 => Some(SamplingFrequencyIndex::F24000),
            22050 => Some(SamplingFrequencyIndex::F22050),
            16000 => Some(SamplingFrequencyIndex::F16000),
            12000 => Some(SamplingFrequencyIndex::F12000),
            11025 => Some(SamplingFrequencyIndex::F11025),
            8000 => Some(SamplingFrequencyIndex::F8000),
            7350 => Some(SamplingFrequencyIndex::F7350),
            _ => None,
        }
    }
}

impl From<SamplingFrequencyIndex> for u8 {
    fn from(value: SamplingFrequencyIndex) -> Self {
        match value {
            SamplingFrequencyIndex::F96000 => 0x0,
            SamplingFrequencyIndex::F88200 => 0x1,
            SamplingFrequencyIndex::F64000 => 0x2,
            SamplingFrequencyIndex::F48000 => 0x3,
            SamplingFrequencyIndex::F44100 => 0x4,
            SamplingFrequencyIndex::F32000 => 0x5,
            SamplingFrequencyIndex::F24000 => 0x6,
            SamplingFrequencyIndex::F22050 => 0x7,
            SamplingFrequencyIndex::F16000 => 0x8,
            SamplingFrequencyIndex::F12000 => 0x9,
            SamplingFrequencyIndex::F11025 => 0xa,
            SamplingFrequencyIndex::F8000 => 0xb,
            SamplingFrequencyIndex::F7350 => 0xc,
            SamplingFrequencyIndex::Reserved(v) => v,
            SamplingFrequencyIndex::Escape => 0xf,
        }
    }
}

impl TryFrom<u8> for SamplingFrequencyIndex {
    type Error = AACCodecError;
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            0x0 => Ok(SamplingFrequencyIndex::F96000),
            0x1 => Ok(SamplingFrequencyIndex::F88200),
            0x2 => Ok(SamplingFrequencyIndex::F64000),
            0x3 => Ok(SamplingFrequencyIndex::F48000),
            0x4 => Ok(SamplingFrequencyIndex::F44100),
            0x5 => Ok(SamplingFrequencyIndex::F32000),
            0x6 => Ok(SamplingFrequencyIndex::F24000),
            0x7 => Ok(SamplingFrequencyIndex::F22050),
            0x8 => Ok(SamplingFrequencyIndex::F16000),
            0x9 => Ok(SamplingFrequencyIndex::F12000),
            0xa => Ok(SamplingFrequencyIndex::F11025),
            0xb => Ok(SamplingFrequencyIndex::F8000),
            0xc => Ok(SamplingFrequencyIndex::F7350),
            0xd | 0xe => Ok(SamplingFrequencyIndex::Reserved(value)),
            0xf => Ok(SamplingFrequencyIndex::Escape),
            _ => Err(AACCodecError::UnknownAACSamplingFrequencyIndex(value)),
        }
    }
}
