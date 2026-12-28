use wire_codec::InspectLabel;

use crate::errors::H264CodecError;

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
#[inspect(
    table = "h264.chroma_format_idc",
    spec = media_standards::H264_V15,
    clause = "Table 6-1"
)]
pub enum ChromaFormatIdc {
    /// Monochrome samples without chroma arrays.
    Monochrome = 0,
    /// Chroma has half the luma resolution horizontally and vertically.
    #[inspect(label = "4:2:0")]
    Chroma420 = 1,
    /// Chroma has half the horizontal luma resolution and full vertical resolution.
    #[inspect(label = "4:2:2")]
    Chroma422 = 2,
    /// All three components have the same sampling resolution.
    #[inspect(label = "4:4:4")]
    Chroma444 = 3,
}

impl ChromaFormatIdc {
    /// Horizontal and vertical log2 spacing relative to luma samples.
    pub const fn subsampling(self) -> Option<(u8, u8)> {
        match self {
            Self::Monochrome => None,
            Self::Chroma420 => Some((1, 1)),
            Self::Chroma422 => Some((1, 0)),
            Self::Chroma444 => Some((0, 0)),
        }
    }
}

impl TryFrom<u8> for ChromaFormatIdc {
    type Error = H264CodecError;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            v if v == Self::Monochrome as u8 => Ok(Self::Monochrome),
            v if v == Self::Chroma420 as u8 => Ok(Self::Chroma420),
            v if v == Self::Chroma422 as u8 => Ok(Self::Chroma422),
            v if v == Self::Chroma444 as u8 => Ok(Self::Chroma444),
            _ => Err(Self::Error::UnknownChromaFormatIdc(value)),
        }
    }
}

impl From<ChromaFormatIdc> for u8 {
    fn from(value: ChromaFormatIdc) -> Self {
        value as u8
    }
}
