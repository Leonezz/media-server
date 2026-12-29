//! Translate H.262-specific structure and sampling codes before
//! preparing a shared raster. Only H.262 field pairs require an even
//! number of macroblock rows for interlaced sequences.
use super::{
    Sequence,
    codes::{ChromaFormat, PictureStructure},
};
use crate::{
    VideoError, VideoResult,
    error::unsupported,
    raster::{FrameLayout, Parity, RowAlignment, Sampling, Scan},
};

impl TryFrom<PictureStructure> for Scan {
    type Error = VideoError;
    fn try_from(structure: PictureStructure) -> VideoResult<Self> {
        match structure {
            PictureStructure::Frame => Ok(Self::Frame),
            PictureStructure::TopField => Ok(Self::Field(Parity::Top)),
            PictureStructure::BottomField => Ok(Self::Field(Parity::Bottom)),
            PictureStructure::Reserved(v) => Err(unsupported("picture_structure", v)),
        }
    }
}

impl Sequence<'_> {
    pub(super) fn row_alignment(self) -> RowAlignment {
        if self.extension().progressive_sequence {
            RowAlignment::Macroblock
        } else {
            RowAlignment::FieldPair
        }
    }
}

impl TryFrom<Sequence<'_>> for FrameLayout {
    type Error = VideoError;
    fn try_from(sequence: Sequence<'_>) -> VideoResult<Self> {
        let sampling = match sequence.extension().chroma_format {
            ChromaFormat::Yuv420 => Sampling::Yuv420,
            ChromaFormat::Yuv422 => Sampling::Yuv422,
            ChromaFormat::Yuv444 => Sampling::Yuv444,
            ChromaFormat::Reserved(v) => return Err(unsupported("chroma_format", v)),
        };
        Self::try_new(sequence.dimensions(), sequence.row_alignment(), sampling)
    }
}
