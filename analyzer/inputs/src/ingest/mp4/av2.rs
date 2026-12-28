//! AV2-ISOBMFF §§3.1–3.3. One sample provides a TU boundary. The stored
//! bytes have no temporal delimiter, and any external OBUs live in stsd.
use std::{collections::HashMap, ops::Range};

use codec_av2::{
    assembly::{Av2LocatedObu, Av2TemporalAssembler},
    obu::Av2Obu,
};
use media_core::sample::{SamplePayload, SampleSource, SourceSpan};
use mp4_adapter::{
    demux::{InterpretedSample, SampleInterpreter},
    errors::Mp4AdapterError,
    track::{validate_av2_sample_clock, validate_av2_sample_dimensions},
};
use mp4_formats::{
    boxes::{Av2CodecConfiguration, Av2PixelInformationBox, Av2Sample, FileTypeBox, SampleEntry},
    fourcc::FourCC,
};
use wire_codec::{WireDecode, WireDecodeWith};

use super::{Captured, Mp4Record, Track, inventory, span_in};
use crate::{
    AnalyzerError, AnalyzerResult, ByteSource, FrameId, FrameKind, MediaFrame, PacketId,
    SnapshotVec, SubUnit, SubUnitId, SubUnitKind, codecs, ingest::IngestDraft, targets, units,
};

pub(super) fn uses_av2(entry: &SampleEntry) -> bool {
    entry.av2_kind().is_some()
}

/// AV2-ISOBMFF §3.1 covers both entry flavours, including protected
/// tracks. A file-level conformance issue leaves every record inspectable.
pub(super) fn check_brand(
    draft: &mut IngestDraft,
    bytes: &ByteSource,
    packet: PacketId,
    payload: Range<usize>,
) -> AnalyzerResult<()> {
    // Bound enumeration and any cross-chunk copy. Exceeding the inspection
    // budget gives no evidence that the file omits a particular brand.
    const MAX_FTYP_BYTES: usize = 1024 * 1024;
    let (code, detail) = if payload.len() > MAX_FTYP_BYTES {
        (
            "MP4_FTYP_BUDGET",
            format!(
                "ftyp payload of {} bytes exceeds the {MAX_FTYP_BYTES}-byte AV2 inspection budget",
                payload.len()
            ),
        )
    } else {
        match FileTypeBox::decode_exact(bytes.slice_bytes(payload)?) {
            Ok(brands) if brands.has_compatible_brand(FourCC::AV02) => return Ok(()),
            Ok(_) => (
                "MP4_AV2_BRAND",
                Mp4AdapterError::MissingAv2Brand.to_string(),
            ),
            Err(error) => ("MP4_INVALID_FTYP", inventory::reason(&error)),
        }
    };
    inventory::issue(draft, packet, None, code, detail);
    Ok(())
}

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
    pub aligned_raster: bool,
    pub pasp: Option<mp4_formats::boxes::PixelAspectRatioBox>,
    pub width: u16,
    pub height: u16,
}

enum Resolver {
    Transport,
    File(Box<Av2TemporalAssembler>),
    Unavailable,
}

pub(super) struct State {
    resolver: Resolver,
    order: crate::ingest::elementary::Av2History,
    // Only the origins of still-addressable parameter sets cross samples.
    origins: HashMap<usize, SubUnitId>,
    declaration: FrameId,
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

fn unsupported(error: &(dyn std::error::Error + 'static)) -> bool {
    std::iter::successors(Some(error), |e| e.source()).any(|e| {
        matches!(
            e.downcast_ref::<Mp4AdapterError>(),
            Some(Mp4AdapterError::UnsupportedCodec(_))
        )
    })
}

impl Track {
    fn av2_configuration(
        &mut self,
        draft: &mut IngestDraft,
        sample: &Mp4Record,
        source: SampleSource,
        captured: Captured,
        units: Units<'_>,
    ) -> FrameId {
        let mut config = sample.clone();
        config.config = Some(FrameId(draft.frames.len() as u32));
        config.source = source;
        config.sync = None;
        config.edited_ns = None;
        self.index_record_with_units(draft, config, captured, Some(units))
    }

    fn av2_declaration(
        &mut self,
        draft: &mut IngestDraft,
        sample: &Mp4Record,
        location: SourceSpan,
        config: &Av2CodecConfiguration,
    ) -> AnalyzerResult<(FrameId, usize)> {
        let range = span_in(&draft.packets[sample.init.0 as usize], location)?;
        let raw = config.as_bytes().clone();
        if raw.len() != range.len() {
            return Err(AnalyzerError::InvalidSampleSource {
                track_id: sample.source.track_id,
                init: sample.init.0,
            });
        }
        let first = range.start + config.first_obu_offset().unwrap_or_default();
        let source = SampleSource {
            payload: SamplePayload::Description(location),
            ..sample.source
        };
        let id = self.av2_configuration(
            draft,
            sample,
            source,
            Captured {
                raw,
                range,
                packets: vec![sample.init],
                codec: codecs::AV2,
                kind: FrameKind::Config,
                damaged: false,
            },
            Units::Configuration(first, config.obus()),
        );
        Ok((id, first))
    }

    fn bind_av2(
        &mut self,
        draft: &mut IngestDraft,
        sample: &mut Mp4Record,
        location: SourceSpan,
        config: &Av2CodecConfiguration,
        transport: bool,
    ) -> AnalyzerResult<FrameId> {
        if let Some(state) = &self.av2
            && sample.config.is_some()
            && transport == matches!(state.resolver, Resolver::Transport)
        {
            return Ok(state.declaration);
        }
        if !transport {
            sample.source.generation = draft.frames.len() as u64 + 1;
        }
        let (id, first) = self.av2_declaration(draft, sample, location, config)?;
        let resolver = if transport {
            Resolver::Transport
        } else {
            let mut assembler = Box::<Av2TemporalAssembler>::default();
            match assembler.install_external_parameters(first, config.obus()) {
                Ok(()) => Resolver::File(assembler),
                Err(error) => {
                    inventory::issue(
                        draft,
                        sample.init,
                        Some(id),
                        "MP4_AV2_UNRESOLVED",
                        error.to_string(),
                    );
                    Resolver::Unavailable
                }
            }
        };
        let origins = draft.frames[id.0 as usize]
            .sub_units
            .iter()
            .map(|&sub| (draft.sub_units[sub.0 as usize].byte_range.start, sub))
            .collect();
        self.av2 = Some(Box::new(State {
            resolver,
            origins,
            declaration: id,
            order: Default::default(),
        }));
        self.config = Some((sample.source.generation, id));
        sample.config = Some(id);
        Ok(id)
    }

    pub(super) fn index_av2(
        &mut self,
        draft: &mut IngestDraft,
        mut record: Mp4Record,
        mut sample: Captured,
        (location, desc): (SourceSpan, &Description),
        previous: Option<Box<State>>,
        interpreted: Option<(
            Result<InterpretedSample, Mp4AdapterError>,
            &SampleInterpreter,
        )>,
    ) -> AnalyzerResult<FrameId> {
        let packet = *sample.packets.last().expect("sample belongs to mdat");
        let mut reader = None;
        let mut failure = None;
        let mut visual_error = None;
        let mut pixel_error = None;
        let transport_error = matches!(&interpreted, Some((Err(e), _)) if !unsupported(e));
        let tu = match interpreted {
            Some((Ok(parsed), interpreter)) => {
                visual_error = parsed.visual_error;
                use codec_common::video::VideoFrameUnit;
                use media_core::MediaFrame::Video;
                let Video {
                    payload: VideoFrameUnit::Av2 { unit },
                    ..
                } = parsed.frame
                else {
                    return Err(AnalyzerError::SampleCodecMismatch {
                        track_id: parsed.source.track_id,
                        init: record.init.0,
                    });
                };
                record.source = parsed.source;
                let declaration =
                    self.bind_av2(draft, &mut record, location, &desc.config, true)?;
                if let Some((source, frame)) = parsed.configuration {
                    let active = match source.payload {
                        SamplePayload::Description(span) if span == location => {
                            if draft.container_configs.mp4.frames[&declaration].source == source {
                                declaration
                            } else {
                                self.av2_declaration(draft, &record, location, &desc.config)?
                                    .0
                            }
                        }
                        SamplePayload::InBand => {
                            // The activation belongs to mdat but has no contiguous
                            // encoding. Keep the physical stsd record separate.
                            let mut packets = sample.packets.clone();
                            let range =
                                super::locate(draft, record.init, source, &mut packets, &frame)?;
                            self.av2_configuration(
                                draft,
                                &record,
                                source,
                                Captured {
                                    raw: Default::default(),
                                    range,
                                    packets,
                                    codec: codecs::AV2,
                                    kind: FrameKind::Config,
                                    damaged: false,
                                },
                                Units::Sample(&[]),
                            )
                        }
                        _ => {
                            return Err(AnalyzerError::InvalidSampleSource {
                                track_id: source.track_id,
                                init: record.init.0,
                            });
                        }
                    };
                    self.config = Some((source.generation, active));
                    record.config = Some(active);
                    let mp4 = &mut draft.container_configs.mp4;
                    mp4.av2_declarations.insert(active, declaration);
                    mp4.configs.insert(
                        active,
                        super::Configuration::Transport(std::sync::Arc::new(frame)),
                    );
                }
                reader = Some(interpreter);
                Some(*unit)
            }
            Some((Err(error), _)) if transport_error => {
                sample.damaged = !crate::ingest::elementary::av2_unresolved(&error);
                failure = Some(inventory::reason(&error));
                None
            }
            None | Some((Err(_), _)) => {
                // The track is still inspectable when its description cannot be
                // represented by a transport MediaFrame.
                self.bind_av2(draft, &mut record, location, &desc.config, false)?;
                let state = self.av2.as_mut().expect("bound AV2 description");
                let framed = Av2Sample::decode_with_exact(sample.raw.clone(), &desc.config);
                let tu = match framed {
                    Err(error) => {
                        sample.damaged = true;
                        failure = Some(error.to_string());
                        None
                    }
                    Ok(framed) => {
                        if let Resolver::File(assembler) = &mut state.resolver {
                            match assembler
                                .assemble_external_unit(sample.range.start, framed.into_obus())
                            {
                                Ok(tu) => Some(tu),
                                Err(error) => {
                                    sample.damaged =
                                        !crate::ingest::elementary::av2_unresolved(&error);
                                    failure = Some(error.to_string());
                                    None
                                }
                            }
                        } else {
                            None
                        }
                    }
                };
                if let Some(unit) = &tu
                    && let Some(pixi) = &desc.pixi
                    && let Err(error) = pixi.validate_direct(unit)
                {
                    pixel_error = Some(error);
                }
                if let Some(unit) = &tu {
                    // A file-only colour description cannot suppress the
                    // same cropped-picture check used by SampleInterpreter.
                    visual_error = validate_av2_sample_dimensions(unit, desc.width, desc.height)
                        .err()
                        .map(Box::new);
                }
                tu
            }
        };
        let Some(tu) = tu else {
            if let Some(state) = &mut self.av2 {
                state.order.reset();
            }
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
            if damaged || transport_error {
                self.invalidate();
            }
            return Ok(id);
        };
        sample.kind = if tu.is_closed_random_access() {
            FrameKind::VideoKey
        } else {
            FrameKind::VideoDelta
        };
        // Validate the original composition offset before any edit or
        // conversion to the movie clock, on both interpretation paths.
        let clock_error = record
            .clock()
            .and_then(|clock| validate_av2_sample_clock(&tu, clock).err());
        sample.damaged |= clock_error.is_some();
        if visual_error.is_some() || pixel_error.is_some() || clock_error.is_some() {
            record.status = super::Mp4DescriptionStatus::Invalid;
        }
        if let Some(link) = draft.container_configs.mp4.av2_alpha.get_mut(&self.id) {
            link.compatible &= desc.aligned_raster
                && mp4_adapter::track::validate_av2_paired_plane(
                    desc.pixi.as_ref(),
                    &tu,
                    link.role,
                )
                .is_ok();
        }
        let first = SubUnitId(draft.sub_units.len() as u32);
        let id =
            self.index_record_with_units(draft, record, sample, Some(Units::Sample(tu.obus())));
        if let Some(error) = clock_error {
            inventory::issue(
                draft,
                packet,
                Some(id),
                "MP4_AV2_SAMPLE_CLOCK",
                inventory::reason(&error),
            );
        }
        if let Some(error) = pixel_error {
            super::alpha::invalidate(draft, self.id);
            inventory::issue(
                draft,
                packet,
                Some(id),
                "MP4_AV2_PIXI",
                inventory::reason(&error),
            );
        }
        if let Some(error) = visual_error {
            inventory::issue(
                draft,
                packet,
                Some(id),
                "MP4_AV2_DIMENSIONS",
                inventory::reason(&*error),
            );
        }
        let state = self.av2.as_mut().expect("bound AV2 description");
        for (&sub, obu) in draft.frames[id.0 as usize].sub_units.iter().zip(tu.obus()) {
            state.origins.insert(obu.offset, sub);
        }
        let added = draft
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
        if let Some(previous) = previous {
            draft.container_configs.video_assembly.handoff_av2_output(
                previous.order,
                &tu,
                added.start,
            );
        }
        // The creation of the physical sample above precedes this commit.
        // Only a complete, supported and independently decodable TU can
        // promote the track, irrespective of stss and sample flags.
        if tu.is_closed_random_access()
            && draft.container_configs.video_assembly.frames()[added.start].reconstruction_supported
            && let Some(info) = &mut draft.tracks[self.id.0 as usize].container_info
        {
            let caps = &mut info.capabilities;
            caps.preview_compatible = caps.demux_supported && caps.indexed && caps.reason.is_none();
        }
        let origin = |offset| state.origins.get(&offset).map(|&sub| (offset, sub));
        state.origins = match reader {
            Some(reader) => reader.av2_parameter_offsets().filter_map(origin).collect(),
            None => {
                let Resolver::File(assembler) = &state.resolver else {
                    unreachable!("file TU")
                };
                assembler.parameter_offsets().filter_map(origin).collect()
            }
        };
        Ok(id)
    }
}
