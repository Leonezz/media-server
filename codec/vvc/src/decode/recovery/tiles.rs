//! H.266 V4 §§7.3.11.1, 7.4.8 and 9.3.4.3.5. Each tile or WPP
//! subset starts a fresh CABAC engine. Its terminating bin determines
//! the actual RBSP boundary even without entry point offsets.
use std::ops::Range;

use wire_codec::{
    BitRead, MsbBitReader, RbspBitCursor,
    inspect::{OwnedRbspBitReader, TracedBitSource},
};

use super::{DecodeError, Result, StatefulSliceHeader};
use crate::{VvcCodecError, VvcCodecResult, VvcNalUnit, access::VvcSliceHeader};

// All byte offsets below are relative to slice_data() after removal
// of emulation-prevention bytes, including when there are several slices.
#[derive(Debug, thiserror::Error)]
struct SubsetFailure {
    slice: Option<usize>,
    index: usize,
    start: usize,
    row: u32,
    #[source]
    cause: DecodeError,
}

impl std::fmt::Display for SubsetFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "VVC ")?;
        if let Some(index) = self.slice {
            write!(f, "slice {index}, ")?;
        }
        write!(
            f,
            "CABAC subset {} at slice data RBSP byte {}, local CTU row {}",
            self.index, self.start, self.row
        )
    }
}

#[derive(Debug, thiserror::Error)]
#[error("VVC slice {index}, CABAC end in slice data RBSP byte {byte}")]
struct SliceEndFailure {
    index: usize,
    byte: u64,
    #[source]
    cause: DecodeError,
}

// §§7.3.2.15 and 9.3.4.3.5. The native picture walker starts a fresh
// arithmetic reader for each slice and keeps its position through
// internal WPP or tile restarts. Only the final boundary is exposed.
pub(super) fn finish_slice(index: usize, sh: &StatefulSliceHeader, consumed: u64) -> Result<()> {
    let end = consumed
        .checked_sub(1)
        .ok_or(DecodeError::InconsistentPicture)?;
    alignment(&sh.trailing_bits, consumed, true)
        .map(|_| ())
        .map_err(|cause| {
            super::backend(SliceEndFailure {
                index,
                byte: end / 8,
                cause,
            })
        })
}

fn alignment(data: &[u8], consumed: u64, last: bool) -> Result<usize> {
    let invalid = || DecodeError::InconsistentPicture;
    let size = usize::try_from(consumed.div_ceil(8)).map_err(|_| invalid())?;
    let (coded, tail) = data.split_at_checked(size).ok_or_else(invalid)?;
    // The last bit shifted into ivlOffset is the alignment one.
    let end = coded.last().ok_or_else(invalid)?;
    let mut bits = MsbBitReader::new(std::slice::from_ref(end));
    bits.skip_bits(((consumed - 1) % 8) as u32)
        .map_err(VvcCodecError::from)?;
    if last {
        crate::syntax::trailing_bits(&mut bits)?;
        if !tail.len().is_multiple_of(2) || tail.iter().any(|&v| v != 0) {
            return Err(invalid());
        }
    } else {
        crate::access::VvcSliceControls::byte_alignment(&mut bits)?;
    }
    Ok(size)
}

pub(super) struct Subsets<'a> {
    payload: &'a [u8],
    ends: Vec<usize>,
    start: usize,
    count: usize,
    index: usize,
    slice: Option<usize>,
}

// §7.4.8 counts entry offsets in the original EBSP, including
// emulation-prevention bytes. The SH and each subset end with a
// nonzero alignment byte. No escape straddles these boundaries.
fn entry_ends(
    nal: &VvcNalUnit,
    slice: &VvcSliceHeader,
    count: usize,
) -> VvcCodecResult<Vec<usize>> {
    let invalid = || VvcCodecError::picture("inconsistent entropy subset boundaries");
    let offsets = &slice.controls.sh_entry_point_offset_minus1;
    if offsets.is_empty() {
        return Ok(Vec::new());
    }
    if offsets.len() + 1 != count {
        return Err(invalid());
    }
    let ebsp = nal.payload().as_ref();
    let mut source = OwnedRbspBitReader::new(ebsp);
    let head = source
        .remaining_rbsp_bits()?
        .checked_sub(slice.unparsed_rbsp_bits)
        .ok_or_else(invalid)?;
    source.skip_bits(head)?;
    let mut data = &ebsp[source.wire_pos(0).byte as usize..];
    let mut end = 0;
    offsets
        .iter()
        .map(|&n| {
            let length = (n as usize).checked_add(1).ok_or_else(invalid)?;
            let (prefix, rest) = data.split_at_checked(length).ok_or_else(invalid)?;
            end += OwnedRbspBitReader::new(prefix).remaining_rbsp_bits()? as usize / 8;
            data = rest;
            Ok(end)
        })
        .collect()
}

impl<'a> Subsets<'a> {
    pub(super) fn new(
        nal: &VvcNalUnit,
        slice: &VvcSliceHeader,
        slice_index: Option<usize>,
        sh: &'a StatefulSliceHeader,
        count: usize,
    ) -> Result<Self> {
        Ok(Self {
            payload: &sh.trailing_bits,
            ends: entry_ends(nal, slice, count)?,
            slice: slice_index,
            start: 0,
            count,
            index: 0,
        })
    }

    pub(super) fn range(&self) -> Range<usize> {
        self.start
            ..self
                .ends
                .get(self.index)
                .copied()
                .unwrap_or(self.payload.len())
    }

    pub(super) fn is_last(&self) -> bool {
        self.index + 1 == self.count
    }

    pub(super) fn failure(&self, row: u32, cause: DecodeError) -> DecodeError {
        match cause {
            DecodeError::Limit | DecodeError::Unsupported(_) => cause,
            _ => super::backend(SubsetFailure {
                slice: self.slice,
                index: self.index,
                start: self.start,
                row,
                cause,
            }),
        }
    }

    pub(super) fn data(&self) -> Result<&'a [u8]> {
        self.payload
            .get(self.range())
            .ok_or(DecodeError::InconsistentPicture)
    }

    pub(super) fn finish_region(&mut self, row: u32, consumed: u64) -> Result<()> {
        if let Some(index) = self.slice {
            if !self.is_last() {
                return Err(DecodeError::InconsistentPicture);
            }
            let byte = self.start as u64
                + consumed
                    .checked_sub(1)
                    .ok_or(DecodeError::InconsistentPicture)?
                    / 8;
            self.finish(consumed)
                .map_err(|cause| super::backend(SliceEndFailure { index, byte, cause }))
        } else {
            self.finish(consumed)
                .map_err(|cause| self.failure(row, cause))
        }
    }

    pub(super) fn finish(&mut self, consumed: u64) -> Result<()> {
        let index = self.index;
        if index >= self.count {
            return Err(DecodeError::InconsistentPicture);
        }
        let data = self.data()?;
        let size = alignment(data, consumed, self.is_last())?;
        if index < self.ends.len() && size != data.len() {
            return Err(
                VvcCodecError::picture("CABAC subset shorter than its entry point offset").into(),
            );
        }
        self.start += size;
        self.index += 1;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{VvcAccessUnitAssembler, VvcAnnexB};
    use bytes::Bytes;
    use wire_codec::WireDecode;

    #[test]
    fn escapes_in_every_vvenc_tile_count_toward_the_signalled_length() {
        let stream = VvcAnnexB::decode_exact(Bytes::from_static(include_bytes!(
            "../../../tests/vvenc-tiles.vvc"
        )))
        .unwrap();
        let mut input = VvcAccessUnitAssembler::default();
        let first = stream
            .units()
            .iter()
            .find_map(|unit| input.push(unit.nal.clone(), ()).unwrap())
            .unwrap();
        assert_eq!(
            first.slices()[0].controls.sh_entry_point_offset_minus1,
            [647, 647, 646]
        );
        let (nal, _) = first
            .units()
            .iter()
            .find(|(n, _)| n.header().nal_unit_type.is_vcl())
            .unwrap();
        assert_eq!(
            entry_ends(nal, &first.slices()[0], 4).unwrap(),
            [647, 1294, 1940]
        );
        assert!(entry_ends(nal, &first.slices()[0], 3).is_err());
    }

    #[test]
    fn only_a_final_aligned_subset_can_have_zero_words() {
        let check = |bytes: &[u8]| {
            let mut data = Subsets {
                payload: bytes,
                ends: vec![2],
                start: 0,
                count: 2,
                index: 0,
                slice: None,
            };
            data.finish(9)?;
            data.finish(11)
        };
        assert!(check(&[12, 0x80, 33, 0x20, 0, 0]).is_ok());
        assert!(check(&[12, 0x80, 33, 0x20, 0]).is_err());
        assert!(check(&[12, 0x80, 33, 0x20, 0, 1]).is_err());
        assert!(check(&[12, 0x81, 33, 0x20]).is_err());
        assert!(check(&[12, 0x80, 33, 0x10]).is_err());
    }
}
