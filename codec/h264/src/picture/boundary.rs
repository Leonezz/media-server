//! Picture boundaries for unframed AVC.

use tokio_util::bytes::Bytes;

use super::NalPlacement;
use crate::{
    nalu_type::NALUType,
    slice::{AvcParameterSets, SliceHeader},
};

/// Incremental picture boundaries for elementary streams without container
/// framing (H.264 §7.4.1.2). Keep configuration units independently addressable.
#[derive(Default)]
pub struct PictureBoundary {
    sets: AvcParameterSets,
    previous: Option<(SliceHeader, (u32, u32))>,
    prefix: bool,
    suffix_allowed: bool,
}

impl PictureBoundary {
    /// Visible luma size selected by the most recently parsed slice. Merely
    /// receiving an SPS does not make it the active sequence for a picture.
    pub fn picture_dimensions(&self) -> Option<(u32, u32)> {
        self.previous.as_ref().map(|(_, size)| *size)
    }

    /// Parsed slice for the most recent NAL, if it was a recognized
    /// primary slice. Presentation grouping can span two access units.
    pub fn last_slice(&self) -> Option<&SliceHeader> {
        self.previous.as_ref().map(|(slice, _)| slice)
    }

    /// Consume a NAL without its length or start code. A missing NAL breaks
    /// grouping without discarding the stream's parameter sets.
    pub fn observe(&mut self, nal: Bytes) -> NalPlacement {
        use NALUType::*;
        use NalPlacement::*;

        let previous = self.previous.take();
        let after_prefix = std::mem::take(&mut self.prefix);
        let suffix_allowed = std::mem::take(&mut self.suffix_allowed);
        let Some(&header) = nal.first() else {
            return Start;
        };
        let ty = NALUType::from_header_byte(header);
        match ty {
            SPS | PPS | SPSExtension => {
                self.sets.observe_bytes(nal);
                return Start;
            }
            AccessUnitDelimiter | SEI => {
                self.prefix = true;
                if ty == AccessUnitDelimiter {
                    return Start;
                }
            }
            IDRSlice | NonIDRSlice => {
                self.suffix_allowed = true;
                // Never guess picture identity from first_mb_in_slice alone.
                if let Ok((slice, sps)) = self.sets.parse_slice(&nal) {
                    let same = previous.is_some_and(|(prev, _)| prev.same_picture(&slice));
                    // The parameter-set store bounds both macroblock counts.
                    let size = (sps.get_video_width() as u32, sps.get_video_height() as u32);
                    self.previous = Some((slice, size));
                    if same {
                        return SamePicture;
                    }
                }
            }
            FillerData | EndOfSequence | EndOfStream if suffix_allowed => {
                self.suffix_allowed = true;
                return SamePicture;
            }
            _ if !ty.is_vcl() => return Start,
            _ => {}
        }
        if after_prefix { AfterPrefix } else { Start }
    }
}
