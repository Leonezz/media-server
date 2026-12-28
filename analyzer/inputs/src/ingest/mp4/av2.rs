//! AV2-ISOBMFF §§3.2–3.3. One sample provides a TU boundary. The stored
//! bytes have no temporal delimiter, and any external OBUs live in stsd.
use std::collections::HashMap;

use codec_av2::{
    assembly::{Av2AssemblyError, Av2LocatedObu, Av2OutputOrder, Av2TemporalAssembler},
    errors::Av2CodecError,
    obu::Av2Obu,
};
use media_core::sample::{SamplePayload, SourceSpan};
use mp4_formats::boxes::{Av2CodecConfiguration, Av2PixelInformationBox, Av2Sample};
use wire_codec::WireDecodeWith;

use super::{Captured, Mp4Record, Track, inventory, span_in};
use crate::{
    AnalyzerError, AnalyzerResult, FrameId, FrameKind, MediaFrame, SnapshotVec, SubUnit, SubUnitId,
    SubUnitKind, codecs, ingest::IngestDraft, targets, units,
};

/// A conservative playback decision does not prove a container sync flag wrong.
pub(super) fn known_access(draft: &IngestDraft, id: FrameId) -> bool {
    use crate::ingest::elementary::FrameSyntax;
    use codec_av2::assembly::Av2RandomAccess;
    draft
        .container_configs
        .video_assembly
        .for_record(id)
        .next()
        .is_some_and(|frame| {
            matches!(
                &frame.syntax,
                FrameSyntax::Av2 {
                    access: Av2RandomAccess::Closed
                        | Av2RandomAccess::OpenOrSwitch
                        | Av2RandomAccess::NotSignalled,
                    ..
                }
            )
        })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Description {
    pub config: Av2CodecConfiguration,
    pub pixi: Option<Av2PixelInformationBox>,
}

#[derive(Default)]
pub(super) struct State {
    assembler: Av2TemporalAssembler,
    order: Av2OutputOrder<SubUnitId>,
    // Only the origins of still-addressable parameter sets cross samples.
    origins: HashMap<usize, SubUnitId>,
    unsupported: bool,
}

pub(super) enum Units<'a> {
    Configuration(usize, &'a [Av2Obu]),
    Sample(&'a [Av2LocatedObu]),
}

impl Units<'_> {
    pub(super) fn index(self, frame: &mut MediaFrame, output: &mut SnapshotVec<SubUnit>) {
        let mut append = |offset: usize, obu: &Av2Obu| {
            let id = SubUnitId(output.len() as u32);
            let h = obu.header();
            output.push(SubUnit {
                id,
                frame_id: frame.id,
                kind: SubUnitKind::Tagged {
                    schema: units::AV2_OBU,
                    code: h.obu_type.as_u8(),
                },
                label: format!(
                    "{} T{} M{} X{}",
                    h.obu_type.name(),
                    h.tlayer_id(),
                    h.mlayer_id(),
                    h.xlayer_id()
                ),
                byte_range: offset..offset + obu.encoded_len(),
                inspect_target: targets::AV2_OBU,
            });
            frame.sub_units.push(id);
        };
        match self {
            Self::Configuration(mut offset, obus) => {
                for obu in obus {
                    append(offset, obu);
                    offset += obu.encoded_len();
                }
            }
            Self::Sample(obus) => {
                for entry in obus {
                    append(entry.offset, &entry.obu);
                }
            }
        }
    }
}

impl Track {
    fn bind_av2(
        &mut self,
        draft: &mut IngestDraft,
        sample: &mut Mp4Record,
        location: SourceSpan,
        config: &Av2CodecConfiguration,
    ) -> AnalyzerResult<()> {
        if sample.config.is_some() && self.av2.is_some() {
            return Ok(());
        }
        let range = span_in(&draft.packets[sample.init.0 as usize], location)?;
        let raw = config.as_bytes().clone();
        if raw.len() != range.len() {
            return Err(AnalyzerError::InvalidSampleSource {
                track_id: sample.source.track_id,
                init: sample.init.0,
            });
        }
        let first = range.start + config.first_obu_offset().unwrap_or_default();
        let mut state = Box::<State>::default();
        let installed = state
            .assembler
            .install_external_parameters(first, config.obus());
        let id = FrameId(draft.frames.len() as u32);
        let generation = u64::from(id.0) + 1;
        self.config = Some((generation, id));
        sample.config = Some(id);
        sample.source.generation = generation;
        let mut declaration = sample.clone();
        declaration.source.payload = SamplePayload::Description(location);
        declaration.sync = None;
        declaration.edited_ns = None;
        self.index_record_with_units(
            draft,
            declaration,
            Captured {
                raw,
                range,
                packets: vec![sample.init],
                codec: codecs::AV2,
                kind: FrameKind::Config,
                damaged: false,
            },
            Some(Units::Configuration(first, config.obus())),
        );
        for &sub in &draft.frames[id.0 as usize].sub_units {
            state
                .origins
                .insert(draft.sub_units[sub.0 as usize].byte_range.start, sub);
        }
        if let Err(error) = installed {
            // Some legal external parameters require context the elementary
            // resolver does not implement. Never drop them and shift offsets.
            state.unsupported = true;
            inventory::issue(
                draft,
                sample.init,
                Some(id),
                "MP4_AV2_UNRESOLVED",
                error.to_string(),
            );
        }
        self.av2 = Some(state);
        Ok(())
    }

    pub(super) fn index_av2(
        &mut self,
        draft: &mut IngestDraft,
        mut record: Mp4Record,
        mut sample: Captured,
        location: SourceSpan,
        desc: &Description,
    ) -> AnalyzerResult<FrameId> {
        self.bind_av2(draft, &mut record, location, &desc.config)?;
        let state = self.av2.as_mut().expect("bound AV2 description");
        let packet = *sample.packets.last().expect("sample belongs to mdat");
        let framed = Av2Sample::decode_with_exact(sample.raw.clone(), &desc.config);
        let mut failure = None;
        let mut tu = match framed {
            Err(error) => {
                sample.damaged = true;
                failure = Some(error.to_string());
                None
            }
            Ok(_) if state.unsupported => None,
            Ok(framed) => match state
                .assembler
                .assemble_external_unit(sample.range.start, framed.into_obus())
            {
                Ok(tu) => Some(tu),
                Err(error) => {
                    sample.damaged = !matches!(
                        &error,
                        Av2CodecError::Assembly {
                            problem: Av2AssemblyError::UnresolvedLayerConfig(_)
                                | Av2AssemblyError::MissingSequence(_)
                                | Av2AssemblyError::MissingMultiFrame(_),
                            ..
                        }
                    );
                    failure = Some(error.to_string());
                    None
                }
            },
        };
        if let Some(unit) = &tu
            && let Some(pixi) = &desc.pixi
            && let Some(first) = unit.frames().first()
            && let Err(error) = pixi.validate_sequence(&first.config().syntax().prefix)
        {
            sample.damaged = true;
            failure = Some(error.to_string());
            tu = None;
        }
        let Some(tu) = tu else {
            state.order.reset();
            let damaged = sample.damaged;
            let id = self.index_record(draft, record, sample);
            if let Some(detail) = failure {
                inventory::issue(
                    draft,
                    packet,
                    Some(id),
                    if damaged {
                        "MP4_AV2_INVALID"
                    } else {
                        "MP4_AV2_UNRESOLVED"
                    },
                    detail,
                );
            }
            if damaged {
                self.invalidate();
            }
            return Ok(id);
        };
        sample.kind = if tu.is_closed_random_access() {
            FrameKind::VideoKey
        } else {
            FrameKind::VideoDelta
        };
        let first = SubUnitId(draft.sub_units.len() as u32);
        let id =
            self.index_record_with_units(draft, record, sample, Some(Units::Sample(tu.obus())));
        let state = self.av2.as_mut().expect("bound AV2 description");
        for (&sub, obu) in draft.frames[id.0 as usize].sub_units.iter().zip(tu.obus()) {
            if obu.obu.sequence_header().is_some() || obu.obu.multi_frame_header().is_some() {
                state.origins.insert(obu.offset, sub);
            }
        }
        draft
            .container_configs
            .video_assembly
            .attach_av2(&draft.sub_units, first, &tu, &mut state.order, |offset| {
                state.origins.get(&offset).copied()
            })
            .ok_or_else(|| {
                let record = &draft.container_configs.mp4.frames[&id];
                AnalyzerError::InvalidSampleSource {
                    track_id: record.source.track_id,
                    init: record.init.0,
                }
            })?;
        state.origins = state
            .assembler
            .parameter_offsets()
            .filter_map(|offset| state.origins.get(&offset).map(|&sub| (offset, sub)))
            .collect();
        Ok(id)
    }
}
