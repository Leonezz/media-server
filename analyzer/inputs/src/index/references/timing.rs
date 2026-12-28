//! Resolve prefix timing only after the first base-layer slice selected its SPS.
//! A failed declaration makes field association unknown. It cannot roll back
//! a successfully reconstructed reference list or change the DPB.

use std::sync::Arc;

use analyzer_core::{
    DisplayStructure, FieldAssociation, FieldParity, PictureSignal, PictureTiming, ReferenceError,
    SourceScan, SubUnitId, SubUnitKind, TimingIndication,
};
use codec_h26x::SeiError;
use codec_hevc::{
    nalu::{HevcLayerId, HevcNaluHeader, HevcNaluType},
    timing::{LocatedInfo, PictureStructure, SourceScanType, TimingContext},
};
use wire_codec::DEFAULT_MAX_WIRE_FRAME_LEN;
use yams_diagnostics::{Diagnostic, Reason, reason};

use super::{IndexedNal, PictureInput};

#[derive(Debug, thiserror::Error)]
enum TimingError {
    #[error("unavailable HEVC timing data")]
    Read(#[from] analyzer_core::AnalyzerError),
    #[error("invalid HEVC prefix header")]
    Header(#[from] codec_hevc::errors::HevcCodecError),
    #[error("invalid HEVC timing prefix")]
    Prefix(#[from] SeiError),
    #[error("HEVC picture timing precedes the temporal sub-layer of its access unit")]
    TemporalLayer,
    #[error("incorrect HEVC prefix type")]
    WrongType,
    #[error("HEVC timing prefix budget exceeded")]
    Limit,
    #[error("inconsistent HEVC timing declarations")]
    Conflict,
}

impl Diagnostic for TimingError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match self {
            Self::Read(error) => return error.diagnostic(),
            Self::Header(error) => return error.diagnostic(),
            Self::Prefix(SeiError::Message {
                index,
                kind,
                source,
            }) => source
                .diagnostic()?
                .field("message_index", *index)
                .field("payload_type", *kind),
            Self::Prefix(SeiError::Framing(source) | SeiError::Limit(source)) => {
                return source.diagnostic();
            }
            Self::Prefix(SeiError::Cancelled) => reason!("hevc.cancelled"),
            Self::TemporalLayer => reason!("references.hevc_timing_layer"),
            Self::WrongType => reason!("references.hevc_prefix_type"),
            Self::Limit => reason!("references.hevc_timing_limit"),
            Self::Conflict => reason!("references.hevc_timing_conflict"),
        })
    }
}

fn structure(value: PictureStructure) -> DisplayStructure {
    use FieldAssociation::{Next, Previous, Unspecified};
    use FieldParity::{Bottom, Top};
    use PictureStructure as S;

    let field = |parity, association| DisplayStructure::Field {
        parity,
        association,
    };
    let interlaced = |first, repeat_first| DisplayStructure::Interlaced {
        first,
        repeat_first,
    };
    match value {
        S::Frame => DisplayStructure::Frame,
        S::Top => field(Top, Unspecified),
        S::Bottom => field(Bottom, Unspecified),
        S::TopBottom => interlaced(Top, false),
        S::BottomTop => interlaced(Bottom, false),
        S::TopBottomTop => interlaced(Top, true),
        S::BottomTopBottom => interlaced(Bottom, true),
        S::FrameDoubling => DisplayStructure::FrameDoubling,
        S::FrameTripling => DisplayStructure::FrameTripling,
        S::TopWithPrevious => field(Top, Previous),
        S::BottomWithPrevious => field(Bottom, Previous),
        S::TopWithNext => field(Top, Next),
        S::BottomWithNext => field(Bottom, Next),
    }
}

fn signal(unit: SubUnitId, value: LocatedInfo) -> PictureSignal {
    let scan = match value.info.source_scan_type {
        SourceScanType::Interlaced => SourceScan::Interlaced,
        SourceScanType::Progressive => SourceScan::Progressive,
        SourceScanType::Unspecified => SourceScan::Unspecified,
    };
    PictureSignal {
        unit,
        span: value.span.shifted_bytes(HevcNaluHeader::LEN as u32),
        structure: structure(value.info.pic_struct),
        scan,
        duplicate: value.info.duplicate_flag,
    }
}

impl PictureInput<'_> {
    fn prefix(
        entry: IndexedNal<'_>,
        context: TimingContext,
        temporal_id: u8,
        remaining: &mut usize,
    ) -> Result<Option<LocatedInfo>, TimingError> {
        let bytes = entry.prefix(HevcNaluHeader::LEN)?;
        let header = HevcNaluHeader::from_prefix(&bytes)?;
        if header.layer_id != HevcLayerId::BASE {
            return Ok(None);
        }
        if header.nal_unit_type != HevcNaluType::PrefixSeiNut {
            return Err(TimingError::WrongType);
        }
        // Only base-layer timing messages consume the aggregate budget.
        let len = entry.byte_len();
        *remaining = remaining.checked_sub(len).ok_or(TimingError::Limit)?;
        let bytes = entry.bytes()?;
        let info = context.read_prefix(&bytes[HevcNaluHeader::LEN..], &mut || false)?;
        // H.265 §7.4.2.2, Note 9. Timing may describe an operation point
        // in a higher temporal sub-layer, but never a lower one.
        if info.is_some() && header.temporal_id_plus1.temporal_id() < temporal_id {
            return Err(TimingError::TemporalLayer);
        }
        Ok(info)
    }

    fn indication(
        &self,
        first: SubUnitId,
        context: TimingContext,
        temporal_id: u8,
    ) -> TimingIndication {
        if !context.expects_info() {
            return TimingIndication::NotSignalled;
        }
        let mut remaining = DEFAULT_MAX_WIRE_FRAME_LEN;
        let mut candidate: Option<(SubUnitId, LocatedInfo)> = None;
        for entry in self.ordered(None) {
            let entry = match entry {
                Ok(entry) if entry.unit.id == first => break,
                Ok(entry) => entry,
                Err(error) => {
                    return TimingIndication::Failed(Arc::new(error.in_frame(self.frame)));
                }
            };
            let unit = entry.unit;
            let id = unit.id;
            let SubUnitKind::Tagged {
                schema: crate::units::HEVC_NALU,
                code,
            } = unit.kind
            else {
                continue;
            };
            if !matches!(
                HevcNaluType::try_from_u8(code),
                Ok(HevcNaluType::PrefixSeiNut)
            ) {
                continue;
            }
            let next =
                Self::prefix(entry, context, temporal_id, &mut remaining).and_then(|value| {
                    if let Some(next) = value {
                        if candidate.is_some_and(|(_, old)| old.info != next.info) {
                            return Err(TimingError::Conflict);
                        }
                        candidate.get_or_insert((id, next));
                    }
                    Ok(())
                });
            if let Err(error) = next {
                return TimingIndication::Failed(Arc::new(ReferenceError::at(
                    self.frame,
                    "references.hevc_timing",
                    Some(id),
                    "Invalid HEVC picture timing",
                    error,
                )));
            }
        }
        match candidate {
            None => TimingIndication::Missing,
            Some((unit, value)) => TimingIndication::Signalled(Box::new(signal(unit, value))),
        }
    }

    pub(super) fn timing(
        &self,
        first: SubUnitId,
        context: TimingContext,
        temporal_id: u8,
    ) -> PictureTiming {
        PictureTiming {
            field_sequence: context.field_sequence(),
            indication: self.indication(first, context, temporal_id),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FrameId, Inputs};

    const BASE: &[u8] = include_bytes!("../../../../decode/tests/field-tff.mp4");

    fn changed(edit: impl FnOnce(&mut [u8])) -> PictureTiming {
        let mut data = BASE.to_vec();
        let prefix = &mut data[48..54];
        assert_eq!(prefix, [0x4e, 1, 1, 1, 0x11, 0x80]);
        edit(prefix);
        let session = Inputs::from_bytes("fields.mp4", data.into(), None).unwrap();
        let first = session.picture_references(FrameId(1)).unwrap();
        // A bad indication neither discards the coded picture nor
        // invalidates the subsequent picture's reference to it.
        assert_eq!(first.poc, 0);
        let next = session.picture_references(FrameId(2)).unwrap();
        assert!(next.slots().flatten().any(|&id| id == FrameId(1)));
        assert!(next.timing().unwrap().structure().is_some());
        first.timing().unwrap().clone()
    }

    #[test]
    fn hevc_missing_damaged_and_contradictory_field_timing_never_imply_a_partner() {
        for timing in [changed(|n| n[1] = 9), changed(|n| n[2] = 200)] {
            assert_eq!(timing.indication, TimingIndication::Missing);
            assert!(timing.structure().is_none());
        }
        for timing in [
            changed(|n| n[4] = 0xd1),
            changed(|n| n[4] = 0x1d),
            changed(|n| n[3] = 3),
        ] {
            let TimingIndication::Failed(error) = &timing.indication else {
                panic!("{timing:?}")
            };
            assert!(error.diagnostic().is_some());
            assert!(std::error::Error::source(error.as_ref()).is_some());
            assert!(timing.structure().is_none());
        }
        let mismatch = changed(|n| n[4] = 0x31);
        assert!(mismatch.structure().is_none());
        let TimingIndication::Signalled(signal) = &mismatch.indication else {
            panic!()
        };
        assert_eq!(
            signal.structure,
            DisplayStructure::Interlaced {
                first: FieldParity::Top,
                repeat_first: false
            }
        );
    }

    #[test]
    fn hevc_projected_units_use_decode_order_and_only_charge_base_prefixes() {
        use crate::index::{parameters::ParameterTimeline, references::ReferenceIndex};
        use crate::{ByteBacking, ByteSource, RecordContext, SnapshotVec, SourceUnit, SubUnit};
        use crate::{
            ParameterKind::{Pps, Sps, Vps},
            ParameterOutcome::{Ignored, Rejected},
        };
        use tokio_util::bytes::Bytes;

        let session = Inputs::from_bytes("fields.mp4", BASE.into(), None).unwrap();
        let mut frame = session.frame(FrameId(1)).unwrap().clone();
        let mut source = BASE.to_vec();
        let extra = source.len();
        source.extend_from_slice(&[0x4e, 9]); // readable enhancement-layer header only
        let parameter_headers = source.len();
        // Only the headers are readable. The last PPS has temporal_id_plus1 = 0.
        let unreadable = [
            ([0x40, 9], 256, Vps, Ignored),
            ([0x42, 9], 256, Sps, Ignored),
            ([0x44, 9], 256, Pps, Ignored),
            ([0x42, 1], usize::from(u16::MAX) + 1, Sps, Rejected),
            ([0x44, 0], 256, Pps, Rejected),
        ];
        for (header, ..) in unreadable {
            source.extend_from_slice(&header);
        }
        let source = ByteSource::from_bytes("projected", source.into());
        let mut units = SnapshotVec::default();
        let mut projected = Vec::new();
        // The indexed offsets are physical. The active parameter snapshots
        // are keyed in the reader's different, monotonically ordered domain.
        let mut before = BASE.len() + 1;
        for range in [
            7709..7733,
            7738..7779,
            7784..7791,
            extra..extra + 2,
            48..54,
            58..1313,
        ] {
            let id = SubUnitId(units.len() as u32);
            let header =
                HevcNaluHeader::from_prefix(&source.slice_bytes(range.clone()).unwrap()).unwrap();
            let backing = match range.start {
                n if n == extra => ByteBacking::StreamSlice {
                    outer_range: range.clone(),
                    layer_range: n..n + DEFAULT_MAX_WIRE_FRAME_LEN + 1,
                },
                48 => ByteBacking::Reassembled {
                    bytes: Bytes::from_static(&BASE[48..54]),
                    source_ranges: vec![1346..1349, 51..54],
                },
                _ => ByteBacking::StreamSlice {
                    outer_range: range.clone(),
                    layer_range: range.clone(),
                },
            };
            let after = before + range.len();
            projected.push(SourceUnit {
                unit: Some(id),
                packet: None,
                target: crate::targets::HEVC_NALU,
                backing,
                before,
                after,
            });
            units.push(SubUnit {
                id,
                frame_id: frame.id,
                kind: SubUnitKind::Tagged {
                    schema: crate::units::HEVC_NALU,
                    code: header.nal_unit_type.as_u8(),
                },
                label: String::new(),
                byte_range: range,
                inspect_target: crate::targets::HEVC_NALU,
            });
            before = after;
        }
        frame.sub_units = units.iter().rev().map(|u| u.id).collect();
        let run = |projection: &[SourceUnit], expected: Option<_>| {
            let record = RecordContext {
                format: crate::formats::MPEG_TS,
                source: &source,
                frame: &frame,
                units: &units,
                projected: Some(Ok(projection)),
                sample: true,
                output: crate::RecordOutput::Unclocked,
                epoch: None,
                description: None,
            };
            let mut params = ParameterTimeline::default();
            params.observe_projected(record, projection).unwrap();
            let changes = params.changes_for(frame.id);
            assert_eq!(changes.len(), 3 + usize::from(expected.is_some()));
            if let Some(expected) = expected {
                let change = changes.last().unwrap();
                assert_eq!((change.kind, change.outcome), expected);
                assert_eq!(change.unit, None);
                assert_eq!(change.ordinal as usize, units.len());
            }
            let slice = &units[5];
            assert!(
                params
                    .at_frame(frame.id, slice.byte_range.start)
                    .hevc()
                    .decoder_parameters(0)
                    .is_none()
            );
            let (revision, active) = params.unit_snapshot(slice).unwrap();
            assert!(active.sets.hevc().decoder_parameters(0).is_some());
            assert!(std::ptr::eq(&active.sets, params.at_unit(slice)));
            // The PPS is active at both the prefix SEI and the following
            // slice, despite their different physical source locations.
            assert_eq!(params.unit_snapshot(&units[4]).unwrap().0, revision);
            let mut index = ReferenceIndex::default();
            index.observe(
                &frame,
                None,
                &units,
                &source,
                Some(projection),
                Some(&params),
            );
            let selected = index.selections.activation(slice.id).unwrap();
            assert_eq!(selected.pps.unwrap().unit, Some(units[2].id));
            assert_eq!(selected.sps.unwrap().unit, Some(units[1].id));
            assert_eq!(selected.vps.unwrap().unit, Some(units[0].id));
            index.picture(frame.id).unwrap().timing().unwrap().clone()
        };
        for (index, (_, length, kind, outcome)) in unreadable.into_iter().enumerate() {
            let start = parameter_headers + index * HevcNaluHeader::LEN;
            projected.push(SourceUnit {
                unit: None,
                packet: None,
                target: crate::targets::HEVC_NALU,
                before,
                after: before + length,
                backing: ByteBacking::StreamSlice {
                    outer_range: start..start + HevcNaluHeader::LEN,
                    layer_range: start..start + length,
                },
            });
            assert!(run(&projected, Some((kind, outcome))).structure().is_some());
            projected.pop();
        }
        let timing = run(&projected, None);
        let TimingIndication::Signalled(ref signal) = timing.indication else {
            panic!("{timing:?}")
        };
        assert_eq!(signal.unit, SubUnitId(4));
        assert_eq!(signal.span.byte_range(), 4..5);
        assert!(matches!(
            timing.structure(),
            Some(DisplayStructure::Field {
                parity: FieldParity::Top,
                ..
            })
        ));

        // With the same oversized span on the base layer, the budget
        // fails before reading any bytes beyond its two-byte header.
        projected[3].backing = ByteBacking::StreamSlice {
            outer_range: 48..54,
            layer_range: 48..48 + DEFAULT_MAX_WIRE_FRAME_LEN + 1,
        };
        let TimingIndication::Failed(error) = run(&projected, None).indication else {
            panic!()
        };
        assert!(matches!(
            yams_diagnostics::find_source::<TimingError>(error.as_ref()),
            Some(TimingError::Limit)
        ));

        projected[3].backing = ByteBacking::Reassembled {
            bytes: Bytes::from_static(&[0x4e, 1, 1, 1, 0x21, 0x80]),
            source_ranges: vec![1346..1349, 1349..1352],
        };
        let TimingIndication::Failed(error) = run(&projected, None).indication else {
            panic!()
        };
        assert!(matches!(
            yams_diagnostics::find_source::<TimingError>(error.as_ref()),
            Some(TimingError::Conflict)
        ));
    }

    #[test]
    fn hevc_temporal_layer_must_cover_the_base_vcl() {
        use crate::DecoderParameters;
        let session = Inputs::from_bytes("fields.mp4", BASE.into(), None).unwrap();
        let frame = &session.frames[1];
        let id = session.picture_references(frame.id).unwrap().slices[0].sub_unit_id;
        let sets = session.hevc_parameter_sets(id).unwrap();
        let slice = sets.parse_slice(&BASE[58..1313]);
        let picture = codec_hevc::picture::PictureTracker::default()
            .push(frame.id.0, [slice])
            .unwrap();
        let input = PictureInput {
            frame,
            units: &session.sub_units,
            source: &session.source,
            projected: None,
        };
        let TimingIndication::Failed(error) = input.indication(id, picture.timing, 1) else {
            panic!()
        };
        assert!(matches!(
            yams_diagnostics::find_source::<TimingError>(error.as_ref()),
            Some(TimingError::TemporalLayer)
        ));
    }

    #[test]
    fn hevc_association_hint_and_duplicate_flag_survive_even_when_not_paired() {
        let timing = changed(|n| {
            n[1] = 2;
            n[4] = 0xb3;
        });
        assert_eq!(
            timing.structure(),
            Some(DisplayStructure::Field {
                parity: FieldParity::Top,
                association: FieldAssociation::Next
            })
        );
        let TimingIndication::Signalled(signal) = timing.indication else {
            panic!()
        };
        assert!(signal.duplicate);
    }
}
