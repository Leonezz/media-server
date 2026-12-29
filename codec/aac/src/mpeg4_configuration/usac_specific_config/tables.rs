//! Code points that are shared by configuration, frame parsing and inspection.

use super::super::audio_specific_config::sampling_frequency_index::{
    Frequency24, KnownFrequencyIndex,
};
use crate::errors::{AACCodecError, AACCodecResult};
use wire_codec::{BitCursor, BitWrite, FieldSpec, InspectLabel};

// One assignment defines the decoder, encoder and inspection table. Closed
// sets only. Extensible code spaces in extensions.rs retain unknown values.
macro_rules! codes {
    ($name:ident, $table:tt, $clause:tt, { $($variant:ident = $code:tt),+ $(,)? }) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
        #[inspect(table = $table, spec = media_standards::ISO_23003_3_2020, clause = $clause)]
        #[repr(u8)]
        pub enum $name { $($variant = $code,)+ }

        impl TryFrom<u8> for $name {
            type Error = AACCodecError;
            fn try_from(code:u8) -> AACCodecResult<Self> {
                match code {
                    $($code => Ok(Self::$variant),)+
                    _ => Err(AACCodecError::InvalidSyntax(concat!("reserved USAC ", stringify!($name)))),
                }
            }
        }

        impl From<$name> for u8 {
            fn from(code:$name) -> Self { code as u8 }
        }
    };
}

codes!(FrameLength, "aac.usac.core_sbr_frame_length_index", "Table 75", {
    Core768 = 0,
    Core1024 = 1,
    Sbr8To3 = 2,
    Sbr2To1 = 3,
    Sbr4To1 = 4,
});

impl FrameLength {
    pub const fn core_samples(self) -> u32 {
        match self {
            Self::Core768 | Self::Sbr8To3 => 768,
            Self::Core1024 | Self::Sbr2To1 | Self::Sbr4To1 => 1024,
        }
    }
    pub const fn output_samples(self) -> u32 {
        match self {
            Self::Core768 | Self::Core1024 => self.core_samples(),
            Self::Sbr8To3 | Self::Sbr2To1 => 2048,
            Self::Sbr4To1 => 4096,
        }
    }
    pub const fn mps_slots(self) -> Option<u8> {
        match self {
            Self::Core768 | Self::Core1024 => None,
            Self::Sbr8To3 | Self::Sbr2To1 => Some(32),
            Self::Sbr4To1 => Some(64),
        }
    }
    pub const fn has_sbr(self) -> bool {
        self.core_samples() != self.output_samples()
    }
}

codes!(ElementType, "aac.usac.element_type", "Table 76", {
    Single = 0, Pair = 1, Lfe = 2, Extension = 3,
});

impl ElementType {
    pub const fn channels(self) -> u8 {
        match self {
            Self::Single | Self::Lfe => 1,
            Self::Pair => 2,
            Self::Extension => 0,
        }
    }
}

codes!(StereoConfig, "aac.usac.stereo_config_index", "Table 77", {
    Regular = 0, MonoMps = 1, ResidualMonoSbr = 2, ResidualStereoSbr = 3,
});

impl StereoConfig {
    pub const fn has_residual(self) -> bool {
        matches!(self, Self::ResidualMonoSbr | Self::ResidualStereoSbr)
    }

    pub const fn core_channels(self) -> u8 {
        if matches!(self, Self::MonoMps) { 1 } else { 2 }
    }
}

codes!(LayoutIndex, "aac.usac.channel_configuration_index", "Table 73", {
    Explicit = 0, Mono = 1, Stereo = 2, ThreeFront = 3, ThreeFrontRearCenter = 4,
    Surround5 = 5, Surround51 = 6, Wide71 = 7, DualMono = 8, StereoRearCenter = 9,
    Quad = 10, Surround61 = 11, Surround71 = 12, Surround222 = 13,
});

codes!(Speaker, "aac.usac.output_channel_position", "Table 74", {
    FrontLeft = 0, FrontRight = 1, FrontCenter = 2, Lfe = 3,
    SurroundLeft = 4, SurroundRight = 5, FrontLeftCenter = 6, FrontRightCenter = 7,
    BackLeft = 8, BackRight = 9, BackCenter = 10, SurroundDirectLeft = 11,
    SurroundDirectRight = 12, SideLeft = 13, SideRight = 14, WideLeft = 15,
    WideRight = 16, TopFrontLeft = 17, TopFrontRight = 18, TopFrontCenter = 19,
    TopBackLeft = 20, TopBackRight = 21, TopBackCenter = 22, TopSideLeft = 23,
    TopSideRight = 24, TopCenter = 25, Lfe2 = 26, BottomFrontLeft = 27,
    BottomFrontRight = 28, BottomFrontCenter = 29, TopSurroundLeft = 30, TopSurroundRight = 31,
});

codes!(MpsResolution, "aac.usac.mps_frequency_resolution", "6.1", {
    Bands28 = 1, Bands20 = 2, Bands14 = 3, Bands10 = 4, Bands7 = 5, Bands5 = 6, Bands4 = 7,
});

impl MpsResolution {
    pub const fn bands(self) -> u8 {
        match self {
            Self::Bands28 => 28,
            Self::Bands20 => 20,
            Self::Bands14 => 14,
            Self::Bands10 => 10,
            Self::Bands7 => 7,
            Self::Bands5 => 5,
            Self::Bands4 => 4,
        }
    }

    /// Table 109. The residual band count can raise the effective value.
    pub const fn default_phase_bands(self) -> u8 {
        match self {
            Self::Bands28 | Self::Bands20 => 10,
            Self::Bands14 => 7,
            Self::Bands10 => 5,
            Self::Bands7 => 3,
            Self::Bands5 | Self::Bands4 => 2,
        }
    }
}

codes!(TemporalShaping, "aac.usac.mps_temporal_shaping", "Table 106", {
    Off = 0, Stp = 1, Ges = 2, Tsd = 3,
});
codes!(Decorrelation, "aac.usac.mps_decorrelation", "Table 16", {
    Mode0 = 0, Mode1 = 1, Mode2 = 2,
});

const INDEX_BITS: u32 = 5;
const EXPLICIT_BITS: u32 = 24;
const EXPLICIT_CODE: u8 = 31;

// 0..=12 uses the MPEG-4 Audio rates. The extended assignments are
// specific to USAC. In particular code 15 is 57.6 kHz, not an escape.
macro_rules! extended_rates {
    ($($code:tt => $variant:ident, $hz:literal, $label:tt;)+) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
        #[inspect(table = "aac.usac.sampling_frequency_index", spec = media_standards::ISO_23003_3_2020, clause = "Table 72")]
        pub(super) enum FrequencyIndex {
            #[inspect(range = 0..=12)]
            Standard(u8),
            $(#[inspect(value = $code, label = $label)] $variant,)+
            #[inspect(range = 13..=14, range = 28..=30, status = reserved)]
            Reserved(u8),
            #[inspect(value = 31)] Escape,
        }

        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum Frequency {
            Standard(KnownFrequencyIndex),
            $($variant,)+
            Explicit(Frequency24),
        }

        impl TryFrom<u8> for FrequencyIndex {
            type Error = AACCodecError;
            fn try_from(value: u8) -> AACCodecResult<Self> {
                match value {
                    0..=12 => Ok(Self::Standard(value)),
                    $($code => Ok(Self::$variant),)+
                    EXPLICIT_CODE => Ok(Self::Escape),
                    13..=14 | 28..=30 => Ok(Self::Reserved(value)),
                    _ => Err(AACCodecError::InvalidSyntax("invalid USAC sampling frequency index")),
                }
            }
        }

        impl Frequency {
            pub const fn hz(self) -> u32 {
                match self {
                    Self::Standard(index) => index.hz(),
                    $(Self::$variant => $hz,)+
                    Self::Explicit(value) => value.get(),
                }
            }
            pub fn index(self) -> u8 {
                match self {
                    Self::Standard(index) => index.into(),
                    $(Self::$variant => $code,)+
                    Self::Explicit(_) => EXPLICIT_CODE,
                }
            }
            pub(super) fn read(b: &mut impl BitCursor, index: FieldSpec, explicit: FieldSpec) -> AACCodecResult<Self> {
                let indexed = b.try_map_bits(index, INDEX_BITS, |code| {
                    match FrequencyIndex::try_from(code as u8)? {
                        FrequencyIndex::Reserved(_) => Err(AACCodecError::InvalidSyntax("reserved USAC sampling frequency index")),
                        valid => Ok(valid),
                    }
                })?;
                match indexed {
                    FrequencyIndex::Standard(value) => Ok(Self::Standard(value.try_into()?)),
                    $(FrequencyIndex::$variant => Ok(Self::$variant),)+
                    FrequencyIndex::Escape => {
                        let hz = b.try_map_bits(explicit, EXPLICIT_BITS, |v| {
                            if v == 0 {
                                return Err(AACCodecError::InvalidSyntax("zero USAC sampling frequency"));
                            }
                            Ok(v as u32)
                        })?;
                        Ok(Self::Explicit(hz.try_into()?))
                    }
                    FrequencyIndex::Reserved(_) => unreachable!("reserved index rejected at its field"),
                }
            }
        }
    };
}

extended_rates! {
    15 => F57600, 57_600, "57600 Hz";
    16 => F51200, 51_200, "51200 Hz";
    17 => F40000, 40_000, "40000 Hz";
    18 => F38400, 38_400, "38400 Hz";
    19 => F34150, 34_150, "34150 Hz";
    20 => F28800, 28_800, "28800 Hz";
    21 => F25600, 25_600, "25600 Hz";
    22 => F20000, 20_000, "20000 Hz";
    23 => F19200, 19_200, "19200 Hz";
    24 => F17075, 17_075, "17075 Hz";
    25 => F14400, 14_400, "14400 Hz";
    26 => F12800, 12_800, "12800 Hz";
    27 => F9600, 9_600, "9600 Hz";
}

impl Frequency {
    pub(super) fn write(self, w: &mut (impl BitWrite + ?Sized)) -> AACCodecResult<()> {
        w.write_bits(INDEX_BITS, self.index().into())?;
        if let Self::Explicit(rate) = self {
            w.write_bits(EXPLICIT_BITS, rate.get().into())?;
        }
        Ok(())
    }
}
