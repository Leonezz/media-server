//! H.266 V4 §§6.1, B.2.2, C.1 and C.2.2 (1603).
//! Preserve the measured input size separately from the decoded NALs.
use super::{VvcAccessUnit, VvcAccessUnitAssembler, VvcCodecResult, VvcNalUnit};
use crate::{VvcAnnexB, VvcAnnexBUnit, access::constraints::level::first_excess};
use std::ops::Range;

/// One complete, unfiltered input in decoding order. Use ordinary push
/// for excerpts, projections, rewrites or packets of unknown origin.
#[derive(Clone, Debug)]
pub enum VvcHrdInput {
    /// A complete NAL unit in a NAL unit stream without transport framing.
    /// The caller supplies every NAL in order. There are no source offsets
    /// from which the assembler could detect omitted NALs.
    NalUnitStream(VvcNalUnit),
    /// A byte-stream NAL unit from the Annex B reader.
    AnnexB(VvcAnnexBUnit),
}

/// Size at the Type II conformance point, when applicable to the stream.
/// This measurement alone does not establish HRD conformance.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VvcTypeIIBytes {
    /// All complete NAL units including headers and emulation prevention.
    NalUnitStream(u64),
    /// All byte-stream bytes including start codes and zero padding.
    AnnexB(u64),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Boundary {
    NextNal,
    External,
    End,
}

#[derive(Clone, Debug)]
pub(super) enum Measurement {
    NalUnitStream(u64),
    // Aligned with the retained NALs. A CPB error can then identify the
    // packet whose prefix, payload or padding exceeded the available bits.
    AnnexB(Vec<u32>),
}

#[derive(Clone, Default)]
enum Pending {
    #[default]
    Empty,
    Unknown,
    Discarded,
    NalUnitStream,
    AnnexB {
        lengths: Vec<u32>,
        more: bool,
    },
}

/// The end offset crosses AU boundaries. If a discarded NAL abuts an
/// inferred boundary we cannot attribute its bytes to either picture.
#[derive(Clone, Default)]
pub(super) struct Coverage {
    current: Pending,
    next: usize,
}

pub(super) enum Record {
    Unknown,
    NalUnitStream,
    AnnexB {
        span: Range<usize>,
        more: bool,
        short: bool,
    },
}

impl Coverage {
    fn observe(&mut self, record: Record, discarded: bool) {
        use Pending::*;
        self.current = match record {
            Record::NalUnitStream if matches!(self.current, Empty | NalUnitStream) => NalUnitStream,
            Record::AnnexB { span, more, short } => {
                let expected = std::mem::replace(&mut self.next, span.end);
                // Each range came through Annex B's MAX_RECORD_BYTES check.
                let len = span.len() as u32;
                match std::mem::take(&mut self.current) {
                    Empty if !short && (span.start == 0 || span.start == expected) => AnnexB {
                        lengths: vec![len],
                        more,
                    },
                    AnnexB { mut lengths, .. } if span.start == expected => {
                        lengths.push(len);
                        AnnexB { lengths, more }
                    }
                    _ => Unknown,
                }
            }
            _ => Unknown,
        };
        if discarded {
            self.current = Discarded;
        }
    }

    pub(super) fn finish(&mut self, bytes: usize, boundary: Boundary) -> Option<Measurement> {
        match std::mem::take(&mut self.current) {
            Pending::NalUnitStream => Some(Measurement::NalUnitStream(bytes as u64)),
            Pending::AnnexB {
                lengths,
                more: false,
            } => Some(Measurement::AnnexB(lengths)),
            Pending::Discarded if boundary == Boundary::NextNal => {
                self.current = Pending::Unknown;
                None
            }
            // A known suffix of a bounded record was not supplied.
            Pending::Empty | Pending::Unknown | Pending::Discarded | Pending::AnnexB { .. } => None,
        }
    }
}

impl<T> VvcAccessUnit<T> {
    pub(in crate::access) fn type_ii_excess(&self, limit: u64) -> Option<usize> {
        match self.type_ii_bytes.as_ref()? {
            Measurement::NalUnitStream(_) => first_excess(
                limit.into(),
                self.units().iter().map(|(nal, _)| nal.encoded_len()),
            ),
            Measurement::AnnexB(lengths) => {
                first_excess(limit.into(), lengths.iter().map(|&len| len as usize))
            }
        }
    }

    /// Original size for a complete, single-format AU. No estimate is made
    /// from a retained subset or as a replacement for missing start codes.
    pub fn type_ii_bytes(&self) -> Option<VvcTypeIIBytes> {
        self.type_ii_bytes.as_ref().map(|size| match size {
            Measurement::NalUnitStream(bytes) => VvcTypeIIBytes::NalUnitStream(*bytes),
            Measurement::AnnexB(lengths) => {
                VvcTypeIIBytes::AnnexB(lengths.iter().copied().map(u64::from).sum())
            }
        })
    }
}

impl<T> VvcAccessUnitAssembler<T> {
    /// As [Self::push], retaining the physical Type II byte count.
    pub fn push_input(
        &mut self,
        input: VvcHrdInput,
        source: T,
    ) -> VvcCodecResult<Option<VvcAccessUnit<T>>> {
        self.push_input_tracked(input, source, |_| {})
    }

    /// As [Self::push_tracked], with explicit stream-format evidence.
    /// Supply every input, including NALs that will be discarded.
    pub fn push_input_tracked(
        &mut self,
        input: VvcHrdInput,
        source: T,
        at: impl FnOnce(&T),
    ) -> VvcCodecResult<Option<VvcAccessUnit<T>>> {
        let (nal, record) = match input {
            VvcHrdInput::NalUnitStream(nal) => (nal, Record::NalUnitStream),
            VvcHrdInput::AnnexB(unit) => {
                let record = unit.extent().map_or(Record::Unknown, |(span, more)| {
                    let short = unit.nal_range.start - unit.packet.start
                        < VvcAnnexB::START_CODE_WITH_ZERO_BYTE_LEN;
                    Record::AnnexB { span, more, short }
                });
                (unit.nal, record)
            }
        };
        self.push_record(nal, record, source, at)
    }

    pub(super) fn push_record(
        &mut self,
        nal: VvcNalUnit,
        record: Record,
        source: T,
        at: impl FnOnce(&T),
    ) -> VvcCodecResult<Option<VvcAccessUnit<T>>> {
        // A skipped packet may have been a suffix of the previous picture.
        if let Pending::AnnexB { more, .. } = &mut self.coverage.current {
            match &record {
                // Only a physically adjacent input can certify the boundary
                // of a packet that was followed by more in this record.
                Record::AnnexB { span, .. } if span.start == self.coverage.next => *more = false,
                Record::AnnexB { span, .. } if *more || span.start != 0 => {
                    self.coverage.current = Pending::Unknown;
                }
                _ => {}
            }
        }
        let discarded = nal.must_discard();
        let ready = self
            .push_inner(nal, source, at)
            .inspect_err(|_| self.reset())?;
        self.coverage.observe(record, discarded);
        Ok(ready)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::VvcAnnexBStream;
    use bytes::Bytes;
    use wire_codec::{WireDecode, WireEncode, nalu::find_annexb_nalu_ranges};

    const VTM: &[u8] = include_bytes!("../../../../../analyzer/inputs/tests/vtm.vvc");

    fn pictures(inputs: impl IntoIterator<Item = VvcHrdInput>) -> Vec<VvcAccessUnit<usize>> {
        let mut reader = VvcAccessUnitAssembler::default();
        let mut out = Vec::new();
        for (i, input) in inputs.into_iter().enumerate() {
            out.extend(reader.push_input_tracked(input, i, |_| panic!()).unwrap());
        }
        out.extend(reader.finish().unwrap());
        out
    }

    #[test]
    fn whole_packets_and_rebound_records_have_the_same_au_sizes() {
        // Two leading zeros, three trailing AU 0 zeros and two final zeros.
        let bytes = Bytes::from([&[0; 2][..], &VTM[..364], &[0; 3], &VTM[364..], &[0; 2]].concat());
        let full = VvcAnnexB::decode_exact(bytes.clone()).unwrap();
        assert_eq!(full.encode_to_bytes().unwrap(), bytes);
        let annex = pictures(full.units().iter().cloned().map(VvcHrdInput::AnnexB));
        let nals = pictures(
            full.units()
                .iter()
                .map(|u| VvcHrdInput::NalUnitStream(u.nal.clone())),
        );
        assert_eq!(annex, nals);
        let mut stream = VvcAnnexBStream::default();
        let mut checked = VvcAccessUnitAssembler::default();
        let mut indexed = Vec::new();
        let mut packets = Vec::new();
        for (i, (mut range, payload)) in find_annexb_nalu_ranges(&bytes).enumerate() {
            if i == 0 {
                range.start = 0;
            }
            let packet = bytes.slice(range.clone());
            let decoded = stream.decode_packet(packet.clone()).unwrap();
            let nal = VvcNalUnit::decode_exact(bytes.slice(payload)).unwrap();
            indexed.extend(checked.finish_before(&nal).unwrap());
            let bound = VvcAnnexBUnit::from_record(&packet, range.start, nal).unwrap();
            assert_eq!(decoded, bound);
            packets.push(VvcHrdInput::AnnexB(decoded));
            indexed.extend(checked.push_input(VvcHrdInput::AnnexB(bound), i).unwrap());
        }
        indexed.extend(checked.finish().unwrap());
        for actual in [&annex, &pictures(packets), &indexed] {
            assert_eq!(actual, &annex);
            assert_eq!(actual.len(), 3);
            for (au, bytes) in actual.iter().zip([369, 98, 95]) {
                let count = Some(VvcTypeIIBytes::AnnexB(bytes));
                assert_eq!(au.type_ii_bytes(), count);
                assert_eq!(au.type_ii_excess(bytes), None);
                assert_eq!(au.type_ii_excess(bytes - 1), Some(au.units().len() - 1));
                assert_eq!(au.type_ii_excess(0), Some(0));
                assert_eq!(au.clone().without_sources().type_ii_bytes(), count);
            }
        }
        assert_eq!(annex[0].type_ii_excess(8), Some(0));
        assert_eq!(annex[0].type_ii_excess(9), Some(1));
        for (au, bytes) in nals.iter().zip([338, 88, 83]) {
            assert_eq!(au.type_ii_excess(bytes), None);
            assert_eq!(au.type_ii_excess(bytes - 1), Some(au.units().len() - 1));
            assert_eq!(
                au.type_ii_bytes(),
                Some(VvcTypeIIBytes::NalUnitStream(bytes))
            );
        }
    }

    #[test]
    fn record_binding_requires_the_exact_original_header_payload_and_framing() {
        let full = VvcAnnexB::decode_exact(VTM).unwrap();
        let aud = &full.units()[0].nal;
        let bind = |packet: &[u8], offset| VvcAnnexBUnit::from_record(packet, offset, aud.clone());
        let mut changed = VTM[..7].to_vec();
        for i in [4, 6] {
            changed[i] ^= 1;
            assert!(bind(&changed, 0).is_err());
            changed[i] ^= 1;
        }
        for packet in [&VTM[..0], &VTM[..6], &VTM[1..7], &VTM[4..7], &VTM[..124]] {
            assert!(bind(packet, 0).is_err());
        }
        assert!(bind(&[&[0][..], &VTM[..7]].concat(), 1).is_err());
        assert!(bind(&VTM[..7], usize::MAX).is_err());
        assert_eq!(bind(&VTM[..7], 0).unwrap(), full.units()[0]);
        let mut mutated = full.units().to_vec();
        mutated[0].packet.end += 1;
        mutated[8].nal_range.end -= 1;
        mutated[12].nal = mutated[0].nal.clone();
        assert!(
            [0, 8, 12]
                .into_iter()
                .all(|i| mutated[i].extent().is_none())
        );
    }

    #[test]
    fn incomplete_sources_do_not_taint_later_complete_pictures() {
        let full = VvcAnnexB::decode_exact(VTM).unwrap();
        let units = full.units();
        let fragment = VvcAnnexB::inspect_fragment(Bytes::from_static(VTM), false)
            .parsed
            .unwrap();
        assert!(
            pictures(fragment.units().iter().cloned().map(VvcHrdInput::AnnexB))
                .iter()
                .all(|p| p.type_ii_bytes().is_none())
        );
        // The reader saw more bytes, but this excerpt ends before AU 0's suffix.
        let cut = pictures(units[..6].iter().cloned().map(VvcHrdInput::AnnexB));
        assert_eq!(cut[0].type_ii_bytes(), None);
        let gap = pictures(
            units
                .iter()
                .enumerate()
                .filter(|(i, _)| *i != 6)
                .map(|(_, u)| VvcHrdInput::AnnexB(u.clone())),
        );
        assert_eq!(gap[0].type_ii_bytes(), None);
        assert_eq!(gap[2].type_ii_bytes(), Some(VvcTypeIIBytes::AnnexB(93)));
        let switched = pictures(
            units[..6].iter().cloned().map(VvcHrdInput::AnnexB).chain(
                units[7..]
                    .iter()
                    .map(|u| VvcHrdInput::NalUnitStream(u.nal.clone())),
            ),
        );
        assert_eq!(switched[0].type_ii_bytes(), None);
        assert_eq!(
            switched[1].type_ii_bytes(),
            Some(VvcTypeIIBytes::NalUnitStream(88))
        );

        for explicit in [false, true] {
            let mut reader = VvcAccessUnitAssembler::default();
            let mut out = Vec::new();
            for (i, unit) in units.iter().enumerate() {
                let ready = if i != 1 {
                    reader.push_input(VvcHrdInput::AnnexB(unit.clone()), ())
                } else if explicit {
                    reader.push_input(VvcHrdInput::NalUnitStream(unit.nal.clone()), ())
                } else {
                    reader.push(unit.nal.clone(), ())
                };
                out.extend(ready.unwrap());
            }
            out.extend(reader.finish().unwrap());
            assert_eq!(out[0].type_ii_bytes(), None);
            assert_eq!(out[1].type_ii_bytes(), Some(VvcTypeIIBytes::AnnexB(98)));
        }
    }

    #[test]
    fn a_configuration_snapshot_cannot_supply_missing_byte_stream_history() {
        let full = VvcAnnexB::decode_exact(VTM).unwrap();
        let first = pictures(full.units().iter().cloned().map(VvcHrdInput::AnnexB));
        let read = |units: &[VvcAnnexBUnit]| {
            let mut reader = VvcAccessUnitAssembler::with_config(first[0].config().clone());
            let mut out = Vec::new();
            for u in units {
                out.extend(
                    reader
                        .push_input(VvcHrdInput::AnnexB(u.clone()), ())
                        .unwrap(),
                );
            }
            out.extend(reader.finish().unwrap());
            out.into_iter()
                .map(|au| au.type_ii_bytes())
                .collect::<Vec<_>>()
        };
        let last = Some(VvcTypeIIBytes::AnnexB(93));
        assert_eq!(read(&full.units()[7..]), [None, last]);
        let bounded = VvcAnnexB::decode_exact(&VTM[364..]).unwrap();
        assert_eq!(
            read(bounded.units()),
            [Some(VvcTypeIIBytes::AnnexB(98)), last]
        );
    }

    #[test]
    fn discarded_input_and_failed_push_are_local_to_the_assembly_branch() {
        let full = VvcAnnexB::decode_exact(VTM).unwrap();
        let mut reader = VvcAccessUnitAssembler::default();
        let push = |r: &mut VvcAccessUnitAssembler, i: usize| {
            r.push_input(VvcHrdInput::NalUnitStream(full.units()[i].nal.clone()), ())
        };
        for i in 0..7 {
            push(&mut reader, i).unwrap();
        }
        let mut fork = reader.clone();
        let discarded = VvcNalUnit::decode_exact(&[0x40, 0x79, 0x81][..]).unwrap();
        assert!(discarded.must_discard());
        let mut empty = VvcAccessUnitAssembler::default();
        empty
            .push_input(VvcHrdInput::NalUnitStream(discarded.clone()), ())
            .unwrap();
        assert!(empty.finish_access_unit().unwrap().is_none());
        for i in 0..7 {
            push(&mut empty, i).unwrap();
        }
        assert_eq!(
            empty.finish_access_unit().unwrap().unwrap().type_ii_bytes(),
            Some(VvcTypeIIBytes::NalUnitStream(338))
        );
        fork.push_input(VvcHrdInput::NalUnitStream(discarded), ())
            .unwrap();
        assert_eq!(
            fork.finish_access_unit().unwrap().unwrap().type_ii_bytes(),
            None
        );
        let expected = Some(VvcTypeIIBytes::NalUnitStream(338));
        assert_eq!(
            reader
                .finish_access_unit()
                .unwrap()
                .unwrap()
                .type_ii_bytes(),
            expected
        );
        // An orphan suffix fails and resets the branch.
        assert!(push(&mut fork, 6).is_err());
        for i in 0..7 {
            push(&mut fork, i).unwrap();
        }
        assert_eq!(
            fork.finish_access_unit().unwrap().unwrap().type_ii_bytes(),
            expected
        );
    }

    #[test]
    fn external_boundary_cannot_certify_an_omitted_suffix() {
        let full = VvcAnnexB::decode_exact(VTM).unwrap();
        let units = full.units();
        let mut reader = VvcAccessUnitAssembler::default();
        for unit in &units[..6] {
            reader
                .push_input(VvcHrdInput::AnnexB(unit.clone()), ())
                .unwrap();
        }
        for picture in [
            reader.clone().finish_access_unit().unwrap(),
            reader.finish_before(&units[7].nal).unwrap(),
        ] {
            assert_eq!(picture.unwrap().type_ii_bytes(), None);
        }
    }

    #[test]
    fn ambiguous_discard_at_a_boundary_precludes_both_sizes() {
        let bytes = [&VTM[..364], &[0, 0, 0, 1, 0x40, 0x79, 0x81], &VTM[364..]].concat();
        let full = VvcAnnexB::decode_exact(Bytes::from(bytes)).unwrap();
        for annex_b in [false, true] {
            for external in [false, true] {
                let mut reader = VvcAccessUnitAssembler::default();
                let mut out = Vec::new();
                for unit in full.units() {
                    if external {
                        out.extend(reader.finish_before(&unit.nal).unwrap());
                    }
                    let input = if annex_b {
                        VvcHrdInput::AnnexB(unit.clone())
                    } else {
                        VvcHrdInput::NalUnitStream(unit.nal.clone())
                    };
                    out.extend(reader.push_input(input, ()).unwrap());
                }
                out.extend(reader.finish().unwrap());
                assert_eq!(out.len(), 3);
                assert_eq!(out[0].type_ii_bytes(), None);
                assert_eq!(out[1].type_ii_bytes(), None);
                assert!(out[2].type_ii_bytes().is_some());
            }
        }
    }
}
