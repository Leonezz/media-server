//! H.266 V4 D.3.1. The limit concerns the physical PU, not each SEI NAL,
//! the SEI's target layer or subpicture, or the entire multi-layer AU.

use crate::{VvcCodecError, VvcCodecResult, VvcNalUnit, VvcSyntax};
use bytes::Bytes;
use codec_h26x::VvcSeiMessages;
use std::{borrow::Cow, collections::HashMap};
use wire_codec::{WireCodecError, ebsp::unescape_ebsp_to_rbsp};

const MAX_IDENTICAL: usize = 4;
type Counts = HashMap<(u32, Bytes), u8>;

/// A PU with at most four constrained payloads needs neither an RBSP
/// buffer nor a table. Remember only the relevant source NAL indices.
#[derive(Clone, Default)]
pub(in crate::access) struct PuSei {
    total: usize,
    pending: [Option<usize>; MAX_IDENTICAL],
    counts: Option<Counts>,
}

impl PuSei {
    /// Indices are relative to the same append-only NAL list until PU end.
    pub(in crate::access) fn observe<T>(
        &mut self,
        units: &[(VvcNalUnit, T)],
        index: usize,
    ) -> VvcCodecResult<()> {
        let nal = &units[index].0;
        let VvcSyntax::Sei(messages) = nal.syntax() else {
            return Ok(());
        };
        let added = messages.pu_payload_count();
        if added == 0 {
            return Ok(());
        }
        let total = self.total + added;
        if total > VvcSeiMessages::MAX_PU_PAYLOADS {
            return Err(WireCodecError::LengthOverflow {
                value: total,
                max: VvcSeiMessages::MAX_PU_PAYLOADS,
            }
            .into());
        }
        if total <= MAX_IDENTICAL {
            self.pending[self.total] = Some(index);
        } else {
            let counts = self.counts.get_or_insert_with(HashMap::new);
            if self.total <= MAX_IDENTICAL {
                for &prior in self.pending.iter().flatten() {
                    record(counts, &units[prior].0)?;
                }
            }
            record(counts, nal)?;
        }
        self.total = total;
        Ok(())
    }
}

fn record(counts: &mut Counts, nal: &VvcNalUnit) -> VvcCodecResult<()> {
    let VvcSyntax::Sei(messages) = nal.syntax() else {
        unreachable!("only constrained SEI NALs are pending")
    };
    // The parser indexed logical offsets. Restore the entire NAL at most
    // once so EPBs spanning a header or payload boundary are handled too.
    let rbsp = match unescape_ebsp_to_rbsp(nal.payload()) {
        Cow::Borrowed(_) => nal.payload().clone(),
        Cow::Owned(bytes) => Bytes::from(bytes),
    };
    for (header, offset) in messages.pu_payloads() {
        let start = offset as usize;
        let end = start
            .checked_add(header.size as usize)
            .filter(|&end| end <= rbsp.len())
            .ok_or_else(|| VvcCodecError::picture("SEI payload outside RBSP"))?;
        // Byte equality resolves hash collisions and includes all payload
        // extension and alignment bits, but no sei_message() header.
        let count = counts
            .entry((header.kind, rbsp.slice(start..end)))
            .or_default();
        if usize::from(*count) == MAX_IDENTICAL {
            return Err(VvcCodecError::picture(
                "more than four identical SEI payloads in a picture unit",
            ));
        }
        *count += 1;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{VvcNaluHeader, VvcNaluType::PrefixSeiNut};
    use wire_codec::ebsp::rbsp_vec_to_ebsp_bytes;

    fn prefix(mut raw: Vec<u8>) -> (VvcNalUnit, ()) {
        raw.push(0x80);
        (
            VvcNalUnit::try_new(
                VvcNaluHeader::new(PrefixSeiNut),
                rbsp_vec_to_ebsp_bytes(raw),
            )
            .unwrap(),
            (),
        )
    }

    #[test]
    fn identity_uses_type_and_all_logical_bytes_not_parsed_values() {
        // Exercise this restriction in isolation. D.3.1 also imposes
        // separate AU-level rules on some differing declarations.
        for (a, b) in [
            (&[0, 0][..], &[1, 0][..]), // EPBs between successive empty records
            (&[145, 0], &[207, 0]),
            (&[147, 2, 18, 0x80], &[147, 2, 18, 0x40]),
            (&[201, 4, 0, 0, 3, 0], &[201, 4, 0, 0, 3, 1]),
        ] {
            let mut tail = vec![42, 3, 0, 0, 1]; // EPB before the final declaration
            tail.extend(a);
            let units = [prefix(a.repeat(4)), prefix(b.repeat(4)), prefix(tail)];
            let mut sei = PuSei::default();
            sei.observe(&units, 0).unwrap();
            assert!(sei.counts.is_none());
            sei.observe(&units, 1).unwrap();
            assert_eq!(sei.counts.as_ref().unwrap().len(), 2);
            assert!(matches!(
                sei.observe(&units, 2),
                Err(VvcCodecError::InvalidPicture { .. })
            ));
        }
    }

    #[test]
    fn budget_counts_constrained_records_across_nals_inclusively() {
        let max = VvcSeiMessages::MAX_PU_PAYLOADS;
        let units = [
            prefix(
                (0..max - 1)
                    .flat_map(|i| {
                        let [hi, lo] = (i as u16).to_be_bytes();
                        [201, 2, hi, lo]
                    })
                    .collect(),
            ),
            prefix(vec![201, 2, 0xff, 0xff]),
            prefix([130, 1, 0x80].repeat(5)),
            prefix(vec![201, 2, 0xff, 0xff]),
        ];
        let mut sei = PuSei::default();
        for i in 0..3 {
            sei.observe(&units, i).unwrap();
        }
        assert_eq!(sei.counts.as_ref().unwrap().len(), max);
        assert!(matches!(sei.observe(&units, 3), Err(VvcCodecError::Wire(
            WireCodecError::LengthOverflow { value, max: limit }
        )) if value == max + 1 && limit == max));
    }
}
