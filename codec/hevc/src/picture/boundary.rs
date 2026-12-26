//! Base-layer access unit boundaries for unframed HEVC (H.265 §7.4.2.4).

use std::collections::HashSet;

use tokio_util::bytes::Bytes;

use super::NalPlacement;
use crate::{
    nalu::{HevcLayerId, HevcNaluHeader, HevcNaluType},
    slice::{HevcParameterSets, SliceSegment},
};

/// Track one stream in decoding order. Parameter sets remain independently
/// addressable even when preceded by an access unit delimiter.
#[derive(Default)]
pub struct PictureBoundary {
    sets: HevcParameterSets,
    first: Option<SliceSegment>,
    // Segment addresses are raster indices, but tiles decode in tile scan
    // order. Reject duplicates without requiring monotonically increasing IDs.
    addresses: HashSet<u64>,
    state: UnitState,
}

#[derive(Default, PartialEq, Eq)]
enum UnitState {
    #[default]
    Empty,
    Prefix,
    Picture,
    EndOfSequence,
}

impl PictureBoundary {
    /// Visible luma size selected by the active first slice segment.
    pub fn picture_dimensions(&self) -> Option<(u32, u32)> {
        let sps = &self.first.as_ref()?.sps.sps;
        Some((sps.cropped_width(), sps.cropped_height()))
    }

    /// Consume one complete NAL without its length or start code. Only a
    /// parsed first slice segment can start a group of consecutive segments.
    pub fn observe(&mut self, nal: Bytes) -> NalPlacement {
        use HevcNaluType::*;
        use NalPlacement::*;

        // Another layer's parameter sets and pictures are opaque here.
        // Keep their bytes in the open unit without advancing layer zero.
        let header = HevcNaluHeader::from_prefix(&nal);
        if matches!(&header, Ok(h) if h.layer_id != HevcLayerId::BASE) {
            return if self.state == UnitState::Empty {
                Start
            } else {
                SamePicture
            };
        }
        let first = self.first.take();
        let previous = std::mem::take(&mut self.state);
        let Ok(header) = header else {
            return Start;
        };
        let ty = header.nal_unit_type;
        if nal.len() == HevcNaluHeader::LEN && !matches!(ty, EosNut | EobNut) {
            return Start;
        }
        match ty {
            VpsNut | SpsNut | PpsNut => {
                self.sets.observe_bytes(nal);
                return Start;
            }
            AudNut | PrefixSeiNut | ReservedNonVcl(41..=44) | Unspecified(48..=55) => {
                self.state = UnitState::Prefix;
                if ty == AudNut {
                    return Start;
                }
            }
            // EOS closes the access unit except for a single trailing EOB.
            EobNut if matches!(previous, UnitState::Picture | UnitState::EndOfSequence) => {
                return SamePicture;
            }
            EosNut if previous == UnitState::Picture => {
                self.state = UnitState::EndOfSequence;
                return SamePicture;
            }
            SuffixSeiNut | FdNut | ReservedNonVcl(45..=47) | Unspecified(56..=63)
                if previous == UnitState::Picture =>
            {
                // Filler may sit between two segments of the same picture.
                if ty == FdNut {
                    self.first = first;
                }
                self.state = UnitState::Picture;
                return SamePicture;
            }
            _ if matches!(ty.as_u8(), 0..=9 | 16..=21) => {
                self.state = UnitState::Picture;
                if let Ok(segment) = self.sets.parse_slice(&nal) {
                    if segment.address == 0 {
                        self.addresses.clear();
                        self.first = Some(segment);
                    } else if first.as_ref().is_some_and(|f| same_picture(f, &segment))
                        && self.addresses.insert(segment.address)
                    {
                        self.first = first;
                        return SamePicture;
                    }
                }
            }
            _ => return Start,
        }
        if previous == UnitState::Prefix {
            AfterPrefix
        } else {
            Start
        }
    }
}

pub(super) fn same_picture(first: &SliceSegment, next: &SliceSegment) -> bool {
    first.address == 0
        && next.address != 0
        && first.base_layer == next.base_layer
        && first.nal_type == next.nal_type
        && first.temporal_id == next.temporal_id
        && first.pps_id == next.pps_id
        && first.pps == next.pps
        && first.sps == next.sps
        && first.independent.as_ref().is_some_and(|reference| {
            next.independent.as_ref().is_none_or(|slice| {
                reference.poc_lsb == slice.poc_lsb
                    && reference.rps == slice.rps
                    && first.coding.as_ref().map(|c| c.output)
                        == next.coding.as_ref().map(|c| c.output)
            })
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_one_eob_can_follow_eos_in_the_same_access_unit() {
        use NalPlacement::*;

        let eos = &[0x48, 1][..];
        let eob = &[0x4a, 1][..];
        for (next, expected) in [
            (eob, SamePicture),
            (eos, Start),
            (&[0x50, 1, 0x80], Start), // suffix SEI
            (&[0x4c, 1, 0x80], Start), // filler
        ] {
            let mut boundary = PictureBoundary::default();
            let mut observe = |nal: &[u8]| boundary.observe(Bytes::copy_from_slice(nal));
            assert_eq!(observe(&[2, 1, 0xd0, 9, 0x78, 0x83, 0x92, 0x60]), Start);
            assert_eq!(observe(eos), SamePicture);
            assert_eq!(observe(next), expected);
            assert_eq!(observe(eob), Start);
        }
    }
}
