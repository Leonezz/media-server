//! H.262 code points. Keep a reserved code distinct from a guessed
//! operating mode. Numeric assignments live here, outside the readers.
use crate::{VideoError, error::invalid};
use wire_codec::InspectLabel;

/// A reserved code that was actually observed in its own table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reserved<T> {
    raw: u8,
    table: std::marker::PhantomData<fn() -> T>,
}

impl<T> Reserved<T> {
    fn new(raw: u8) -> Self {
        Self {
            raw,
            table: std::marker::PhantomData,
        }
    }
}

impl<T> From<Reserved<T>> for u64 {
    fn from(v: Reserved<T>) -> Self {
        v.raw.into()
    }
}

// Use the same numeric assignments for construction, reverse mapping
// and the field reference table. A code outside these sets is forbidden.
macro_rules! codes {
    ($name:ident, $table:literal, $clause:literal, $width:literal, $field:literal, {
        $($key:literal => $variant:ident,)+
    } reserved [$($single:literal),*] [$($lo:literal ..= $hi:literal),*]) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
        #[inspect(table = $table, spec = media_standards::H262_2012, clause = $clause)]
        pub enum $name {
            $(
                #[inspect(value = $key)]
                $variant,
            )+
            #[inspect($(value = $single,)* $(range = $lo..=$hi,)* status = reserved)]
            Reserved(Reserved<Self>),
        }

        impl $name {
            pub(super) const BITS: u32 = $width;
        }

        impl TryFrom<u8> for $name {
            type Error = VideoError;
            fn try_from(code: u8) -> Result<Self, Self::Error> {
                match code {
                    $($key => Ok(Self::$variant),)+
                    $($single => Ok(Self::Reserved(Reserved::new(code))),)*
                    $($lo..=$hi => Ok(Self::Reserved(Reserved::new(code))),)*
                    _ => Err(invalid($field, code)),
                }
            }
        }

        impl From<$name> for u8 {
            fn from(code: $name) -> u8 {
                match code {
                    $($name::$variant => $key,)+
                    $name::Reserved(v) => v.raw,
                }
            }
        }
    };
}

/// One-based slice_vertical_position, before a possible extension.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlicePosition(u8);

impl From<SlicePosition> for u64 {
    fn from(v: SlicePosition) -> Self {
        v.0.into()
    }
}
impl From<SlicePosition> for u8 {
    fn from(v: SlicePosition) -> Self {
        v.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
#[inspect(table="h262.start_code",spec=media_standards::H262_2012,clause="Table 6-1")]
pub enum StartCode {
    #[inspect(value = 0x00)]
    Picture,
    #[inspect(range=0x01..=0xaf)]
    Slice(SlicePosition),
    #[inspect(value = 0xb2)]
    UserData,
    #[inspect(value = 0xb3)]
    SequenceHeader,
    #[inspect(value = 0xb4)]
    SequenceError,
    #[inspect(value = 0xb5)]
    Extension,
    #[inspect(value = 0xb7)]
    SequenceEnd,
    #[inspect(value = 0xb8)]
    Group,
    #[inspect(range=0xb0..=0xb1,value=0xb6,status=reserved)]
    Reserved(Reserved<Self>),
}

impl TryFrom<u8> for StartCode {
    type Error = VideoError;
    fn try_from(code: u8) -> Result<Self, Self::Error> {
        Ok(match code {
            0x00 => Self::Picture,
            0x01..=0xaf => Self::Slice(SlicePosition(code)),
            0xb2 => Self::UserData,
            0xb3 => Self::SequenceHeader,
            0xb4 => Self::SequenceError,
            0xb5 => Self::Extension,
            0xb7 => Self::SequenceEnd,
            0xb8 => Self::Group,
            0xb0..=0xb1 | 0xb6 => Self::Reserved(Reserved::new(code)),
            // Systems start codes are outside a video elementary stream.
            0xb9..=0xff => return Err(invalid("system_start_code", code)),
        })
    }
}

impl From<StartCode> for u8 {
    fn from(code: StartCode) -> u8 {
        match code {
            StartCode::Picture => 0,
            StartCode::Slice(v) => v.into(),
            StartCode::UserData => 0xb2,
            StartCode::SequenceHeader => 0xb3,
            StartCode::SequenceError => 0xb4,
            StartCode::Extension => 0xb5,
            StartCode::SequenceEnd => 0xb7,
            StartCode::Group => 0xb8,
            StartCode::Reserved(v) => v.raw,
        }
    }
}

codes!(ExtensionId, "h262.extension_start_code_identifier", "Table 6-2", 4, "extension_start_code_identifier", {
    1 => Sequence,
    2 => SequenceDisplay,
    3 => QuantMatrix,
    4 => Copyright,
    5 => SequenceScalable,
    7 => PictureDisplay,
    8 => PictureCoding,
    9 => PictureSpatialScalable,
    10 => PictureTemporalScalable,
    11 => CameraParameters,
    12 => ItuT,
} reserved [0, 6] [13..=15]);

codes!(AspectRatio, "h262.aspect_ratio_information", "Table 6-3", 4, "aspect_ratio_information", {
    1 => SquareSamples,
    2 => Display4By3,
    3 => Display16By9,
    4 => Display221By100,
} reserved [] [5..=15]);

codes!(FrameRate, "h262.frame_rate_code", "Table 6-4", 4, "frame_rate_code", {
    1 => Fps24000Over1001,
    2 => Fps24,
    3 => Fps25,
    4 => Fps30000Over1001,
    5 => Fps30,
    6 => Fps50,
    7 => Fps60000Over1001,
    8 => Fps60,
} reserved [] [9..=15]);

impl FrameRate {
    /// Frame rate before the sequence extension multiplier.
    pub fn ratio(self) -> Option<(u32, u32)> {
        Some(match self {
            Self::Fps24000Over1001 => (24000, 1001),
            Self::Fps24 => (24, 1),
            Self::Fps25 => (25, 1),
            Self::Fps30000Over1001 => (30000, 1001),
            Self::Fps30 => (30, 1),
            Self::Fps50 => (50, 1),
            Self::Fps60000Over1001 => (60000, 1001),
            Self::Fps60 => (60, 1),
            Self::Reserved(_) => return None,
        })
    }
}

codes!(ChromaFormat, "h262.chroma_format", "Table 6-5", 2, "chroma_format", {
    1 => Yuv420,
    2 => Yuv422,
    3 => Yuv444,
} reserved [0] []);

codes!(VideoFormat, "h262.video_format", "Table 6-6", 3, "video_format", {
    0 => Component,
    1 => Pal,
    2 => Ntsc,
    3 => Secam,
    4 => Mac,
    5 => Unspecified,
} reserved [] [6..=7]);

codes!(PictureType, "h262.picture_coding_type", "Table 6-12", 3, "picture_coding_type", {
    1 => Intra,
    2 => Predictive,
    3 => Bidirectional,
} reserved [] [5..=7]);

codes!(PictureStructure, "h262.picture_structure", "Table 6-14", 2, "picture_structure", {
    1 => TopField,
    2 => BottomField,
    3 => Frame,
} reserved [0] []);

codes!(Profile, "h262.profile_identification", "Table 8-2", 3, "profile_identification", {
    1 => High,
    2 => SpatiallyScalable,
    3 => SnrScalable,
    4 => Main,
    5 => Simple,
} reserved [0, 6, 7] []);

codes!(Level, "h262.level_identification", "Table 8-3", 4, "level_identification", {
    2 => HighP,
    4 => High,
    6 => High1440,
    8 => Main,
    10 => Low,
} reserved [3, 5, 7, 9] [0..=1, 11..=15]);

// The escape bit is read independently. The remaining seven bits are
// a single assignment, not separable profile and level bitfields.
codes!(EscapeProfileLevel, "h262.profile_and_level_indication", "Table 8-4", 7, "profile_and_level_indication", {
    2 => Yuv422High,
    5 => Yuv422Main,
    10 => MultiViewHigh,
    11 => MultiViewHigh1440,
    13 => MultiViewMain,
    14 => MultiViewLow,
} reserved [12] [0..=1, 3..=4, 6..=9, 15..=127]);

codes!(FCode, "h262.f_code", "Table 7-8", 4, "f_code", {
    1 => F1,
    2 => F2,
    3 => F3,
    4 => F4,
    5 => F5,
    6 => F6,
    7 => F7,
    8 => F8,
    9 => F9,
    15 => Unused,
} reserved [] [10..=14]);

// H.262 (2012) Tables 6-7 to 6-9 predate H.273. Zero is forbidden in
// all three tables, 3 is reserved and later assignments must remain
// reserved when reading this edition.
codes!(ColourPrimaries, "h262.colour_primaries", "Table 6-7", 8, "colour_primaries", {
    0x01 => Bt709,
    0x02 => Unspecified,
    0x04 => Bt470M,
    0x05 => Bt470Bg,
    0x06 => Smpte170M,
    0x07 => Smpte240M,
} reserved [0x03] [0x08..=0xff]);

codes!(TransferCharacteristics, "h262.transfer_characteristics", "Table 6-8", 8, "transfer_characteristics", {
    0x01 => Bt709,
    0x02 => Unspecified,
    0x04 => Gamma22,
    0x05 => Gamma28,
    0x06 => Smpte170M,
    0x07 => Smpte240M,
    0x08 => Linear,
    0x09 => Log100,
    0x0a => Log316,
    0x0b => Iec61966_2_4,
    0x0c => Bt1361,
} reserved [0x03] [0x0d..=0xff]);

codes!(MatrixCoefficients, "h262.matrix_coefficients", "Table 6-9", 8, "matrix_coefficients", {
    0x01 => Bt709,
    0x02 => Unspecified,
    0x04 => Fcc,
    0x05 => Bt470Bg,
    0x06 => Smpte170M,
    0x07 => Smpte240M,
    0x08 => YCgCo,
} reserved [0x03] [0x09..=0xff]);
