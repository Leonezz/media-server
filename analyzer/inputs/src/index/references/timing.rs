//! Resolve prefix timing only after the first base-layer slice selected its SPS.
//! A failed declaration makes field association unknown. It cannot roll back
//! a successfully reconstructed reference list or change the DPB.

use std::sync::Arc;

use analyzer_core::{
    ByteBacking, DisplayStructure, FieldAssociation, FieldParity, PictureSignal, PictureTiming,
    ReferenceError, SourceScan, SubUnit, SubUnitId, SubUnitKind, TimingIndication,
};
use codec_h26x::SeiError;
use codec_hevc::{
    nalu::{HevcLayerId, HevcNaluHeader, HevcNaluType},
    timing::{LocatedInfo, PictureStructure, SourceScanType, TimingContext},
};
use wire_codec::DEFAULT_MAX_WIRE_FRAME_LEN;
use yams_diagnostics::{Diagnostic, Reason, reason};

use super::PictureInput;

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
        &self,
        unit: &SubUnit,
        context: TimingContext,
        temporal_id: u8,
        remaining: &mut usize,
    ) -> Result<Option<LocatedInfo>, TimingError> {
        // Charge the actual projection before gathering a chunked stream range.
        let backing = self.projection(unit).map(|p| &p.backing);
        let len = backing.map_or_else(|| unit.byte_range.len(), ByteBacking::byte_len);
        *remaining = remaining.checked_sub(len).ok_or(TimingError::Limit)?;
        let bytes = match backing {
            Some(backing) => backing.source_bytes(self.source)?,
            None => self.source.slice_bytes(unit.byte_range.clone())?,
        };
        let header = HevcNaluHeader::from_prefix(&bytes)?;
        if header.layer_id != HevcLayerId::BASE {
            return Ok(None);
        }
        if header.nal_unit_type != HevcNaluType::PrefixSeiNut {
            return Err(TimingError::WrongType);
        }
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
        for &id in self.frame.sub_units.iter().take_while(|&&id| id != first) {
            let Some(unit) = self.units.get(id.0 as usize) else {
                continue;
            };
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
            let next = self
                .prefix(unit, context, temporal_id, &mut remaining)
                .and_then(|value| {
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
