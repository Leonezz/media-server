//! In-band configuration and application metadata from complete NAL units.
//! Picture reference lists remain independent of RPU availability.
use super::{Algorithm, Producers, RecordProducer, dovi::History};
use crate::{
    AnalyzerResult, FieldOrigin, RecordContext, SubUnitKind, TrackId,
    presentation::PresentationIndex,
};
use codec_hevc::nalu::{HevcLayerId, HevcNaluHeader, HevcNaluType};

#[derive(Debug, Clone, Default)]
pub(crate) struct NalConfig {
    history: History,
}

impl Producers<NalConfig> {
    pub(crate) fn rpus(&self, track: TrackId) -> Option<&History> {
        Some(&self.tracks.get(&track)?.algorithm.history)
    }
}

impl Algorithm for NalConfig {
    fn begin_record(&mut self, record: RecordContext<'_>) {
        if record.frame.codec == crate::codecs::HEVC {
            self.history.begin(record);
            // An in-band parameter record can return before the common reset.
            if record.frame.kind == crate::FrameKind::Config {
                self.history.reset();
            }
        }
    }
    fn in_band_parameter(kind: &SubUnitKind) -> bool {
        crate::index::parameters::is_parameter_unit(kind)
    }

    fn reset(&mut self, _: &mut PresentationIndex) {
        self.history.reset();
    }

    fn process(p: &mut RecordProducer<'_, Self>, record: RecordContext<'_>) -> AnalyzerResult<()> {
        let frame = record.frame;
        if frame.codec != crate::codecs::HEVC {
            return Ok(());
        }
        let state = &mut p.state;
        if let Some(projection) = record.projected {
            let Ok(units) = projection else {
                state.history.reset();
                return Ok(());
            };
            for unit in units
                .iter()
                .filter(|u| u.target == crate::targets::HEVC_NALU)
            {
                let bytes = unit.backing.source_bytes(record.source)?;
                state.nal(
                    FieldOrigin {
                        frame: frame.id,
                        unit: unit.unit,
                        before: unit.before,
                    },
                    &bytes,
                );
            }
        } else {
            for unit in record.children() {
                let SubUnitKind::Tagged {
                    schema: crate::units::HEVC_NALU,
                    code,
                } = unit.kind
                else {
                    continue;
                };
                let Ok(kind) = HevcNaluType::try_from_u8(code) else {
                    state.history.reset();
                    continue;
                };
                if kind != HevcNaluType::DOLBY_VISION_CANDIDATE && !boundary(kind) {
                    continue;
                }
                let before = unit.byte_range.start;
                let bytes = record.source.slice_bytes(unit.byte_range.clone())?;
                state.nal(
                    FieldOrigin {
                        frame: frame.id,
                        unit: Some(unit.id),
                        before,
                    },
                    &bytes,
                );
            }
        }
        Ok(())
    }
}

fn boundary(kind: HevcNaluType) -> bool {
    kind.is_parameter_set() || matches!(kind, HevcNaluType::EosNut | HevcNaluType::EobNut)
}

impl NalConfig {
    fn nal(&mut self, origin: FieldOrigin, bytes: &[u8]) {
        let Ok(header) = HevcNaluHeader::from_prefix(bytes) else {
            self.history.reset();
            return;
        };
        if header.layer_id != HevcLayerId::BASE {
            return;
        }
        let payload = &bytes[HevcNaluHeader::LEN..];
        if boundary(header.nal_unit_type) {
            self.history.reset();
        } else if header.is_dolby_vision(payload.first().copied()) {
            self.history.hevc(origin, payload);
        }
    }
}
