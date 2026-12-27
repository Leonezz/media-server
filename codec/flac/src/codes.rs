//! RFC 9639 §§9.1.1–9.1.4 and §9.2.7. Selectors survive re-encoding even where a
//! literal and a table entry can both describe the same audio properties.
use crate::FlacError;
use wire_codec::InspectLabel;

macro_rules! code_table {
    ($name:ident, $table:literal, $clause:literal, $error:ident, {$($key:literal => $value:ident: $label:literal),+ $(,)?}) => {
        #[repr(u8)]
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, InspectLabel)]
        #[inspect(table = $table, spec = media_standards::RFC9639, clause = $clause)]
        pub enum $name {
            $(#[inspect(label = $label)] $value = $key,)+
        }
        impl TryFrom<u8> for $name {
            type Error = FlacError;
            fn try_from(code: u8) -> Result<Self, Self::Error> {
                match code {
                    $($key => Ok(Self::$value),)+
                    other => Err(FlacError::$error(other)),
                }
            }
        }
        impl From<$name> for u8 {
            fn from(value: $name) -> Self { value as u8 }
        }
    };
}

code_table!(BlockCode, "flac.block_size", "9.1.1", BlockCode, {
    1 => Samples192: "192 samples",
    2 => Samples576: "576 samples",
    3 => Samples1152: "1152 samples",
    4 => Samples2304: "2304 samples",
    5 => Samples4608: "4608 samples",
    6 => Byte: "Block size minus one follows in 8 bits",
    7 => Word: "Block size minus one follows in 16 bits",
    8 => Samples256: "256 samples",
    9 => Samples512: "512 samples",
    10 => Samples1024: "1024 samples",
    11 => Samples2048: "2048 samples",
    12 => Samples4096: "4096 samples",
    13 => Samples8192: "8192 samples",
    14 => Samples16384: "16384 samples",
    15 => Samples32768: "32768 samples",
});

code_table!(RateCode, "flac.sample_rate", "9.1.2", RateCode, {
    0 => StreamInfo: "STREAMINFO sample rate",
    1 => Hz88200: "88.2 kHz",
    2 => Hz176400: "176.4 kHz",
    3 => Hz192000: "192 kHz",
    4 => Hz8000: "8 kHz",
    5 => Hz16000: "16 kHz",
    6 => Hz22050: "22.05 kHz",
    7 => Hz24000: "24 kHz",
    8 => Hz32000: "32 kHz",
    9 => Hz44100: "44.1 kHz",
    10 => Hz48000: "48 kHz",
    11 => Hz96000: "96 kHz",
    12 => Kilohertz: "8-bit rate in kHz follows",
    13 => Hertz: "16-bit rate in Hz follows",
    14 => TensOfHertz: "16-bit rate in units of 10 Hz follows",
});

code_table!(ChannelAssignment, "flac.channel_assignment", "9.1.3", ChannelCode, {
    0 => Mono: "Mono",
    1 => Stereo: "Left, right",
    2 => Three: "Left, right, centre",
    3 => Quad: "Front left, front right, back left, back right",
    4 => Five: "Front left, front right, centre, back/surround left, back/surround right",
    5 => FiveOne: "Front left, front right, centre, LFE, back/surround left, back/surround right",
    6 => SixOne: "Front left, front right, centre, LFE, back centre, side left, side right",
    7 => SevenOne: "Front left, front right, centre, LFE, back left, back right, side left, side right",
    8 => LeftSide: "Left and side",
    9 => SideRight: "Side and right",
    10 => MidSide: "Mid and side",
});
impl ChannelAssignment {
    pub const fn channels(self) -> u8 {
        match self {
            Self::LeftSide | Self::SideRight | Self::MidSide => 2,
            independent => independent as u8 + 1,
        }
    }
}

code_table!(DepthCode, "flac.bit_depth", "9.1.4", DepthCode, {
    0 => StreamInfo: "STREAMINFO bit depth",
    1 => Bits8: "8 bits per sample",
    2 => Bits12: "12 bits per sample",
    4 => Bits16: "16 bits per sample",
    5 => Bits20: "20 bits per sample",
    6 => Bits24: "24 bits per sample",
    7 => Bits32: "32 bits per sample",
});

code_table!(ResidualMethod, "flac.residual_coding_method", "9.2.7", ResidualMethod, {
    0 => Rice4: "Partitioned Rice with 4-bit parameters",
    1 => Rice5: "Partitioned Rice with 5-bit parameters",
});
