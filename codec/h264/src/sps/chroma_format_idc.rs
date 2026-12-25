use wire_codec::InspectLabel;

use crate::errors::H264CodecError;

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
pub enum ChromaFormatIdc {
    Monochrome = 0,
    #[inspect(label = "4:2:0")]
    Chroma420 = 1,
    #[inspect(label = "4:2:2")]
    Chroma422 = 2,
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
            0 => Ok(ChromaFormatIdc::Monochrome),
            1 => Ok(ChromaFormatIdc::Chroma420),
            2 => Ok(ChromaFormatIdc::Chroma422),
            3 => Ok(ChromaFormatIdc::Chroma444),
            _ => Err(Self::Error::UnknownChromaFormatIdc(value)),
        }
    }
}

impl From<ChromaFormatIdc> for u8 {
    fn from(value: ChromaFormatIdc) -> Self {
        match value {
            ChromaFormatIdc::Monochrome => 0,
            ChromaFormatIdc::Chroma420 => 1,
            ChromaFormatIdc::Chroma422 => 2,
            ChromaFormatIdc::Chroma444 => 3,
        }
    }
}
