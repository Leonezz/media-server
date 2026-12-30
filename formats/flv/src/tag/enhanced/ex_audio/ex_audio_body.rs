use wire_codec::{InspectLabel, WireSchema};

use crate::errors::FLVError;
/// Enhanced RTMP v2 multichannel speaker ordering mode.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
#[inspect(table = "flv.audio_channel_order", spec = media_standards::ENHANCED_RTMP_V2)]
pub enum AudioChannelOrder {
    /// Only the channel count is declared without speaker position assignments.
    #[inspect(status = unspecified)]
    Unspecified = 0,
    /// Channels follow ascending AudioChannel bit positions selected by a 32-bit speaker flag mask.
    Native = 1,
    /// Channels follow an explicit ordered array of AudioChannel identifiers.
    Custom = 2,
}

impl From<AudioChannelOrder> for u8 {
    fn from(value: AudioChannelOrder) -> Self {
        value as u8
    }
}

impl TryFrom<u8> for AudioChannelOrder {
    type Error = FLVError;
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Self::Unspecified),
            1 => Ok(Self::Native),
            2 => Ok(Self::Custom),
            _ => Err(FLVError::UnknownChannelOrder(value)),
        }
    }
}

impl AudioChannelOrder {
    pub(super) fn checked_count(self, count: usize) -> Result<u8, FLVError> {
        let max = match self {
            Self::Native => AUDIO_CHANNEL_INDEXES.len(),
            Self::Unspecified | Self::Custom => u8::MAX as usize,
        };
        if !(1..=max).contains(&count) {
            return Err(FLVError::InvalidChannelCount {
                order: self.into(),
                count,
                max,
            });
        }
        Ok(count as u8)
    }
}

pub mod audio_channel_mask {
    // Mask used to indicate which channels are present in the stream.
    // masks for commonly used speaker configurations
    // <https://en.wikipedia.org/wiki/Surround_sound#Standard_speaker_channels>
    pub const FRONT_LEFT: u32 = 0x000001;
    pub const FRONT_RIGHT: u32 = 0x000002;
    pub const FRONT_CENTER: u32 = 0x000004;
    pub const LOW_FREQUENCY1: u32 = 0x000008;
    pub const BACK_LEFT: u32 = 0x000010;
    pub const BACK_RIGHT: u32 = 0x000020;
    pub const FRONT_LEFT_CENTER: u32 = 0x000040;
    pub const FRONT_RIGHT_CENTER: u32 = 0x000080;
    pub const BACK_CENTER: u32 = 0x000100;
    pub const SIDE_LEFT: u32 = 0x000200;
    pub const SIDE_RIGHT: u32 = 0x000400;
    pub const TOP_CENTER: u32 = 0x000800;
    pub const TOP_FRONT_LEFT: u32 = 0x001000;
    pub const TOP_FRONT_CENTER: u32 = 0x002000;
    pub const TOP_FRONT_RIGHT: u32 = 0x004000;
    pub const TOP_BACK_LEFT: u32 = 0x008000;
    pub const TOP_BACK_CENTER: u32 = 0x010000;
    pub const TOP_BACK_RIGHT: u32 = 0x020000;
    // Completes 22.2 multichannel audio, as
    // standardized in SMPTE ST2036-2-2008
    // see - <https://en.wikipedia.org/wiki/22.2_surround_sound>
    pub const LOW_FREQUENCY2: u32 = 0x040000;
    pub const TOP_SIDE_LEFT: u32 = 0x080000;
    pub const TOP_SIDE_RIGHT: u32 = 0x100000;
    pub const BOTTOM_FRONT_CENTER: u32 = 0x200000;
    pub const BOTTOM_FRONT_LEFT: u32 = 0x400000;
    pub const BOTTOM_FRONT_RIGHT: u32 = 0x800000;
}

/// Enhanced RTMP v2 speaker channel position identifiers (covering up to 22.2 surround).
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
#[inspect(table = "flv.audio_channel", spec = media_standards::ENHANCED_RTMP_V2)]
pub enum AudioChannel {
    /// Front left speaker (bit 0).
    FrontLeft = 0,
    /// Front right speaker (bit 1).
    FrontRight = 1,
    /// Front center speaker (bit 2).
    FrontCenter = 2,
    /// Low-frequency effects channel 1 (bit 3).
    LowFrequency1 = 3,
    /// Back left speaker (bit 4).
    BackLeft = 4,
    /// Back right speaker (bit 5).
    BackRight = 5,
    /// Front left-of-center speaker (bit 6).
    FrontLeftCenter = 6,
    /// Front right-of-center speaker (bit 7).
    FrontRightCenter = 7,
    /// Back center speaker (bit 8).
    BackCenter = 8,
    /// Side left speaker (bit 9).
    SideLeft = 9,
    /// Side right speaker (bit 10).
    SideRight = 10,
    /// Top center speaker (bit 11).
    TopCenter = 11,
    /// Top front left speaker (bit 12).
    TopFrontLeft = 12,
    /// Top front center speaker (bit 13).
    TopFrontCenter = 13,
    /// Top front right speaker (bit 14).
    TopFrontRight = 14,
    /// Top back left speaker (bit 15).
    TopBackLeft = 15,
    /// Top back center speaker (bit 16).
    TopBackCenter = 16,
    /// Top back right speaker (bit 17).
    TopBackRight = 17,
    /// Low-frequency effects channel 2 for 22.2 surround (bit 18).
    LowFrequency2 = 18,
    /// Top side left speaker for 22.2 surround (bit 19).
    TopSideLeft = 19,
    /// Top side right speaker for 22.2 surround (bit 20).
    TopSideRight = 20,
    /// Bottom front center speaker for 22.2 surround (bit 21).
    BottomFrontCenter = 21,
    /// Bottom front left speaker for 22.2 surround (bit 22).
    BottomFrontLeft = 22,
    /// Bottom front right speaker for 22.2 surround (bit 23).
    BottomFrontRight = 23,
    // 24 - Reserved
    // ... // 0xfd - reserved
    /// Empty channel slot that can be skipped (custom order only).
    Unused = 0xfe,
    /// Active channel whose speaker position is unknown (custom order only).
    Unknown = 0xff,
}

pub const AUDIO_CHANNEL_INDEXES: [AudioChannel; 24] = [
    AudioChannel::FrontLeft, // = 0, // i.e., FrontLeft is assigned to channel zero
    AudioChannel::FrontRight, // = 1,
    AudioChannel::FrontCenter, //  = 2,
    AudioChannel::LowFrequency1, // = 3,
    AudioChannel::BackLeft,  // = 4,
    AudioChannel::BackRight, // = 5,
    AudioChannel::FrontLeftCenter, // = 6,
    AudioChannel::FrontRightCenter, // = 7,
    AudioChannel::BackCenter, // = 8,
    AudioChannel::SideLeft,  // = 9,
    AudioChannel::SideRight, // = 10,
    AudioChannel::TopCenter, //= 11,
    AudioChannel::TopFrontLeft, // = 12,
    AudioChannel::TopFrontCenter, // = 13,
    AudioChannel::TopFrontRight, // = 14,
    AudioChannel::TopBackLeft, // = 15,
    AudioChannel::TopBackCenter, // = 16,
    AudioChannel::TopBackRight, // = 17,
    AudioChannel::LowFrequency2, // = 18,
    AudioChannel::TopSideLeft, // = 19,
    AudioChannel::TopSideRight, // = 20,
    AudioChannel::BottomFrontCenter, // = 21,
    AudioChannel::BottomFrontLeft, // = 22,
    AudioChannel::BottomFrontRight, // = 23,
];

impl From<AudioChannel> for u8 {
    fn from(value: AudioChannel) -> Self {
        value as u8
    }
}

impl TryFrom<u8> for AudioChannel {
    type Error = FLVError;
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        if value < 24 {
            return Ok(AUDIO_CHANNEL_INDEXES[value as usize]);
        }

        if value == u8::from(AudioChannel::Unused) {
            return Ok(AudioChannel::Unused);
        }

        if value == u8::from(AudioChannel::Unknown) {
            return Ok(AudioChannel::Unknown);
        }

        Err(FLVError::UnknownAudioChannel(value))
    }
}

/// Collect the known speaker positions in a decoded mapping. Custom slots
/// marked Unused or Unknown have no corresponding speaker bit.
pub fn make_channel_masks(channels: &[AudioChannel]) -> u32 {
    channels.iter().fold(0, |mask, &channel| match channel {
        AudioChannel::Unknown | AudioChannel::Unused => mask,
        _ => mask | (1 << channel as u8),
    })
}

/// Enhanced RTMP v2 ExAudioTagBody multichannel speaker layout configuration.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(
    name = "audio_multichannel_config",
    reference(spec = media_standards::ENHANCED_RTMP_V2, role = syntax)
)]
#[wire_transient(
    channel_count,
    domain = Numeric,
    doc = "Number of audio channels declared in the stream.",
    note = "Must be at least 1; at most 24 in Native order and at most 255 in Unspecified or Custom order."
)]
#[wire_scope(
    channel_mask,
    doc = "32-bit big-endian audioChannelFlags bitfield present only when channel_order is Native (1)."
)]
#[wire_transient(
    reserved,
    domain = Reserved,
    hex,
    doc = "Upper 8 reserved bits (bits 31..24) of audioChannelFlags.",
    note = "Must be zero."
)]
#[wire_scope(
    speaker,
    doc = "Individual speaker flag position indexed by AudioChannel ID (23 down to 0 on the wire)."
)]
#[wire_transient(
    present,
    domain = Flag,
    doc = "A set bit includes this speaker and a clear bit omits it. The number of set bits must equal channel_count."
)]
#[wire_scope(
    channel,
    doc = "Indexed entry in the explicit Custom channel mapping list."
)]
pub struct AudioMultichannelConfig {
    /// Selects whether channel layout is Unspecified (0), Native bitmask (1), or Custom array (2).
    #[wire(values = AudioChannelOrder)]
    pub channel_order: AudioChannelOrder,
    /// Speaker position identifier for each slot in Custom order (derived from channel_mask in Native order).
    #[wire(values = AudioChannel)]
    pub channel_mapping: Vec<AudioChannel>,
}
