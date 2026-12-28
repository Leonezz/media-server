//! Validate only the external syntax needed to delimit a slice. No
//! prediction state or reconstructed samples are held here.
use crate::h262::codes::{ChromaFormat, PictureStructure, PictureType};
use crate::h262::{PictureCoding, PictureHeader, Sequence};
use crate::{
    VideoResult,
    error::{invalid, unsupported},
    h262::codes::SlicePosition,
};

const MB_SIDE: u16 = 16;
const TALL_THRESHOLD: u16 = 2800;
const BASE_ROWS: u16 = 128;

/// Context for the non-scalable grammar (Tables B.2–B.4). A caller using
/// scalable extensions must select a different grammar, including for
/// data partitioning. No context is inferred from the slice bytes.
#[derive(Debug, Clone, Copy)]
pub struct NonScalable<'a> {
    pub(in crate::h262) coding: &'a PictureCoding,
    pub(super) kind: PictureType,
    pub(in crate::h262) chroma: ChromaFormat,
    pub(super) tall: bool,
    columns: u16,
    rows: u16,
}

impl<'a> NonScalable<'a> {
    pub fn try_new(
        seq: Sequence<'_>,
        picture: &PictureHeader,
        coding: &'a PictureCoding,
    ) -> VideoResult<Self> {
        let (width, height) = seq.dimensions();
        let ext = seq.extension();
        let kind = picture.picture_coding_type;
        let chroma = ext.chroma_format;
        if let PictureType::Reserved(v) = kind {
            return Err(unsupported("picture_coding_type", v));
        }
        if let ChromaFormat::Reserved(v) = chroma {
            return Err(unsupported("chroma_format", v));
        }
        let field = match coding.picture_structure {
            PictureStructure::Frame => false,
            PictureStructure::TopField | PictureStructure::BottomField => true,
            PictureStructure::Reserved(v) => return Err(unsupported("picture_structure", v)),
        };
        if field && coding.frame_pred_frame_dct
            || ext.progressive_sequence && !coding.frame_pred_frame_dct
        {
            return Err(invalid(
                "frame_pred_frame_dct",
                u8::from(coding.frame_pred_frame_dct),
            ));
        }
        if field && coding.progressive_frame
            || ext.progressive_sequence && !coding.progressive_frame
        {
            return Err(invalid(
                "progressive_frame",
                u8::from(coding.progressive_frame),
            ));
        }
        // §6.3.3 rounds an interlaced sequence to complete field pairs.
        let rows = if ext.progressive_sequence {
            height.div_ceil(MB_SIDE)
        } else {
            height.div_ceil(2 * MB_SIDE) * if field { 1 } else { 2 }
        };
        Ok(Self {
            coding,
            kind,
            chroma,
            tall: height > TALL_THRESHOLD,
            columns: width.div_ceil(MB_SIDE),
            rows,
        })
    }

    pub fn columns(self) -> u16 {
        self.columns
    }
    pub fn rows(self) -> u16 {
        self.rows
    }

    pub(super) fn check_vertical(self, position: SlicePosition) -> VideoResult<()> {
        let end = if self.tall {
            BASE_ROWS.min(self.rows)
        } else {
            self.rows
        };
        if u16::from(u8::from(position)) > end {
            return Err(invalid("slice_vertical_position", position));
        }
        Ok(())
    }

    pub(super) fn check_extension(self, position: SlicePosition, upper: u8) -> VideoResult<u8> {
        if row(position, Some(upper)) >= self.rows {
            return Err(invalid("slice_vertical_position_extension", upper));
        }
        Ok(upper)
    }
}

pub(super) fn row(position: SlicePosition, upper: Option<u8>) -> u16 {
    u16::from(upper.unwrap_or_default()) * BASE_ROWS + u16::from(u8::from(position)) - 1
}
