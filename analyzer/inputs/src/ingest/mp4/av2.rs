//! AV2-ISOBMFF §§3.1–3.3. One sample provides a TU boundary. The stored
//! bytes have no temporal delimiter, and any external OBUs live in stsd.
use std::{collections::HashMap, ops::Range};

use analyzer_core::presentation::AuxiliaryPlane;
use codec_av2::{
    assembly::{Av2LocatedObu, Av2TemporalAssembler, Av2TemporalUnit},
    content::Av2Color,
    obu::Av2Obu,
    seq::Av2ChromaFormat,
};
use media_core::sample::{SamplePayload, SampleSource, SourceSpan};
use mp4_adapter::{
    demux::{
        Av2DirectBinding, Av2DirectLayer, Av2SampleProjection, SampleInterpreter,
        bind_av2_file_sample, decode_av2_file_sample,
    },
    errors::{Mp4AdapterError, Mp4AdapterResult},
    fragment::TrackSample,
    timeline::IndexedSample,
    track::{
        Av2EmbeddedAlpha, Av2EmbeddedAlphaPair, validate_av2_composition_offset,
        validate_av2_sample_clock, validate_av2_sample_dimensions, validate_av2_temporal_points,
    },
};
use mp4_formats::{
    boxes::{
        Av2CodecConfiguration, Av2PixelInformationBox, FileTypeBox, PixelChannelId, SampleEntry,
    },
    fourcc::FourCC,
};
use wire_codec::WireDecode;
use yams_diagnostics::ResultExt;

use super::{Captured, Mp4Record, Track, inventory, span_in};
use crate::ingest::elementary::{Av2Group, Av2History, Av2PointCursor};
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
    pub has_direct_properties: bool,
    pub pasp: Option<mp4_formats::boxes::PixelAspectRatioBox>,
    pub width: u16,
    pub height: u16,
}

// AV2-ISOBMFF §3.2.3.2 permits these channels without an embedded-layer
// declaration. Only a single channel can establish the whole plane's role.
pub(crate) fn direct_auxiliary(pixi: &Av2PixelInformationBox) -> Option<AuxiliaryPlane> {
    let [channel] = pixi.channels() else {
        return None;
    };
    if channel
        .subsampling
        .is_some_and(|grid| !grid.is_full_resolution())
    {
        return None;
    }
    match channel.channel_idc {
        PixelChannelId::Alpha => Some(AuxiliaryPlane::Alpha),
        PixelChannelId::Depth => Some(AuxiliaryPlane::Depth),
        _ => None,
    }
}

pub(super) struct State {
    // One physical description owns one decoding and display history.
    // A transport projection may stop being possible partway through it.
    assembler: Av2TemporalAssembler,
    // Consecutive samples across description changes, never across a gap.
    samples: u64,
    file_only: bool,
    direct: Av2DirectBinding,
    embedded: Option<Av2EmbeddedAlpha>,
    order: Av2History,
    selector: Option<Box<Av2PointCursor>>,
    // The first samples of a new entry can all be excluded. Hand off
    // pending displays only at the first retained instruction.
    deferred: Option<Box<Av2History>>,
    // Only the origins of still-addressable parameter sets cross samples.
    origins: HashMap<usize, SubUnitId>,
    declaration: FrameId,
}

/// A complete file must account for every declared sample on each AV2
/// track. An invalid or non-local sample, or a reset, cannot be repaired
/// by a later key. Unrelated tracks do not acquire AV2 end semantics.
pub(super) fn finish_file(
    draft: &mut IngestDraft,
    mut indexer: super::Mp4Indexer,
) -> AnalyzerResult<()> {
    let mut found = false;
    for track in &draft.tracks {
        if !draft.container_configs.mp4.descriptions[&track.id]
            .iter()
            .any(|d| d.codec == codecs::AV2)
        {
            continue;
        }
        let incomplete = || {
            AnalyzerError::InvalidRange(format!(
                "Incomplete AV2 history for MP4 track {}",
                track.id.0
            ))
        };
        let declared = track
            .container_info
            .as_ref()
            .and_then(|i| i.declared_sample_count)
            .ok_or_else(incomplete)?;
        if declared == 0 {
            continue;
        }
        let source = track
            .init_packet
            .zip(track.source_track_id)
            .ok_or_else(incomplete)?;
        let indexed = indexer
            .tracks
            .remove(&source)
            .filter(|t| t.id == track.id)
            .ok_or_else(incomplete)?;
        // An unused AV2 entry does not turn e.g. an AVC track into an
        // AV2 bitstream. Require positive evidence for every other sample.
        if indexed.non_av2_samples == declared {
            continue;
        }
        let state = indexed.av2.ok_or_else(incomplete)?;
        if state.samples != declared {
            return Err(incomplete());
        }
        let index = &mut draft.container_configs.video_assembly;
        let history = state.close(index.av2_complete_stream())?;
        if index.av2_complete_stream() {
            index.finish_av2(history)?;
        } else if !history.has_frames() {
            return Err(AnalyzerError::EmptyInput("AV2 operating point"));
        }
        found = true;
    }
    if !found {
        return Err(AnalyzerError::UnsupportedFormat(
            "No AV2 track in the MP4 file".into(),
        ));
    }
    Ok(())
}

impl State {
    // Each MP4 sample is already delimited and committed. Validate the
    // previous parameter bank before moving its output queue to a new slot.
    fn close(self, complete: bool) -> AnalyzerResult<Av2History> {
        if complete {
            if self
                .assembler
                .finish_bitstream()
                .diagnose(AnalyzerError::InvalidRecord)?
                .is_some()
            {
                return Err(AnalyzerError::InvalidRange(
                    "Incomplete AV2 sample boundary".into(),
                ));
            }
            if let Some(cursor) = self.selector {
                cursor
                    .selector
                    .finish_bitstream()
                    .diagnose(AnalyzerError::InvalidRecord)?;
            }
        }
        Ok(self.deferred.map_or(self.order, |pending| *pending))
    }

    fn retain_origins(&mut self) {
        self.origins = self
            .assembler
            .parameter_offsets()
            .chain(
                self.selector
                    .iter()
                    .flat_map(|cursor| cursor.selector.parameter_offsets()),
            )
            .filter_map(|offset| self.origins.get(&offset).map(|&sub| (offset, sub)))
            .collect();
    }

    fn embedded_pairs(
        &mut self,
        desc: &Description,
        unit: &Av2TemporalUnit,
        direct: Option<Av2DirectLayer>,
    ) -> Mp4AdapterResult<Option<std::sync::Arc<[Av2EmbeddedAlphaPair]>>> {
        let Some(pixi) = &desc.pixi else {
            return Ok(None);
        };
        let state = match &mut self.embedded {
            Some(state) => state,
            slot @ None => slot.insert(Av2EmbeddedAlpha::new(&desc.config, Some(pixi))?),
        };
        // §3.5.1.2 requires an active LCR to associate embedded opacity.
        // Report a lost direct colour binding under §3.2.3 alone when
        // neither the current declarations nor a prior pair suggest alpha.
        if direct.is_none()
            && state.pairs().is_empty()
            && mp4_adapter::track::av2_allows_colour_preview(Some(pixi))
            && unit.frames().iter().all(|f| f.layer_selection().is_none())
        {
            return Ok(None);
        }
        let pairs = state.observe(unit, direct)?;
        Ok((!pairs.is_empty()).then_some(pairs))
    }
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

fn nclx(color: Option<crate::VideoColor>) -> Mp4AdapterResult<Option<Av2Color>> {
    let Some(crate::VideoColor {
        primaries: Some(primaries),
        transfer: Some(transfer),
        matrix: Some(matrix),
        full_range: Some(range),
    }) = color
    else {
        return Ok(None);
    };
    Ok(Some(Av2Color::try_new(primaries, transfer, matrix, range)?))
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
    ) -> AnalyzerResult<FrameId> {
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
        Ok(id)
    }

    pub(super) fn index_av2(
        &mut self,
        draft: &mut IngestDraft,
        mut record: Mp4Record,
        mut sample: Captured,
        (location, desc, color): (SourceSpan, &Description, Option<crate::VideoColor>),
        previous: Option<Box<State>>,
        (reader, indexed, span, item): (
            &mut SampleInterpreter,
            IndexedSample,
            SourceSpan,
            &TrackSample,
        ),
    ) -> AnalyzerResult<FrameId> {
        let sap = item.sap.as_ref();
        let packet = *sample.packets.last().expect("sample belongs to mdat");
        let track_id = record.source.track_id;
        let complete = draft.container_configs.video_assembly.av2_complete_stream();
        let point = draft
            .container_configs
            .video_assembly
            .requested_av2_operating_point();
        let strict = complete || point.is_some();
        if strict && self.pending_gap {
            return Err(AnalyzerError::InvalidSampleSource {
                track_id,
                init: record.init.0,
            });
        }
        // Bind the bank once. The first sample can also activate an external
        // configuration, so assign the physical record's generation afterwards.
        let initial = if self.av2.is_none() {
            Some(span_in(&draft.packets[record.init.0 as usize], location)?.start)
        } else {
            None
        };
        let file_only = self.av2.as_ref().is_some_and(|state| state.file_only);
        let mut bound = None;
        let mut decode = || -> Mp4AdapterResult<_> {
            let assembler = if let Some(offset) = initial {
                let (full, selector) = bind_av2_file_sample(&desc.config, offset as u64, point)?;
                &mut bound.insert((Box::new(full), selector)).0
            } else {
                &mut self.av2.as_mut().expect("bound AV2 description").assembler
            };
            // Use the physical capture offset, which can differ from the
            // demux stream's logical offset. The SampleSource stays box-relative.
            let unit = decode_av2_file_sample(
                assembler,
                &desc.config,
                sample.range.start as u64,
                sample.raw.clone(),
            )?;
            if file_only {
                Ok((unit, Av2SampleProjection::File))
            } else {
                reader.project_av2(unit, indexed, span)
            }
        };
        let decoded = decode();
        if let Ok((_, Av2SampleProjection::Transport { source, .. })) = &decoded {
            record.source = *source;
        } else if initial.is_some() {
            record.source.generation = draft.frames.len() as u64 + 1;
        }
        if initial.is_some() {
            let id = self.av2_declaration(draft, &record, location, &desc.config)?;
            if let Some((assembler, selector)) = bound {
                let origins = draft.frames[id.0 as usize]
                    .sub_units
                    .iter()
                    .map(|&sub| (draft.sub_units[sub.0 as usize].byte_range.start, sub))
                    .collect();
                self.av2 = Some(Box::new(State {
                    assembler: *assembler,
                    selector: selector.map(|s| Av2PointCursor::new(s, Some(id))),
                    deferred: None,
                    samples: previous.as_ref().map_or(0, |old| old.samples),
                    file_only: false,
                    direct: Av2DirectBinding::default(),
                    embedded: None,
                    order: Default::default(),
                    origins,
                    declaration: id,
                }));
            }
            self.config = Some((record.source.generation, id));
            record.config = Some(id);
        }
        let (tu, activation) = match decoded {
            Ok(parsed) => parsed,
            Err(error) if strict => return Err(error).diagnose(AnalyzerError::InvalidRecord),
            Err(error) => {
                let damaged = !crate::ingest::elementary::av2_unresolved(&error);
                sample.damaged = damaged;
                // Missing coded bytes do not erase independent evidence
                // from the track or fragment's grouping boxes.
                let fault = sap.and_then(|groups| groups.validate_av2(None).err());
                if fault.is_some() {
                    record.status = super::Mp4DescriptionStatus::Invalid;
                }
                let id = self.index_record(draft, record, sample);
                if let Some(error) = fault {
                    inventory::sap_issue(draft, packet, Some(id), track_id, error);
                }
                inventory::issue(
                    draft,
                    packet,
                    Some(id),
                    if damaged {
                        "MP4_AV2_INVALID"
                    } else {
                        "MP4_AV2_UNRESOLVED"
                    },
                    inventory::reason(&error),
                );
                reader.invalidate();
                self.invalidate();
                return Ok(id);
            }
        };
        let declaration = self
            .av2
            .as_ref()
            .expect("bound AV2 description")
            .declaration;
        let mut conflict = None;
        if let Av2SampleProjection::Transport { configuration, .. } = activation {
            if let Some(config) = configuration {
                let (source, frame) = *config;
                let active = match source.payload {
                    SamplePayload::Description(span) if span == location => {
                        if draft.container_configs.mp4.frames[&declaration].source == source {
                            declaration
                        } else {
                            self.av2_declaration(draft, &record, location, &desc.config)?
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
                mp4.configs.insert(active, std::sync::Arc::new(frame));
            }
        } else if !file_only {
            if let Av2SampleProjection::PropertyConflict(error) = activation {
                conflict = Some(*error);
            }
            reader.invalidate();
            self.av2.as_mut().expect("bound AV2 description").file_only = true;
            // A new in-band activation is not a new physical av2C. Leave any
            // earlier transport projection available to its original samples.
            let active = if draft
                .container_configs
                .mp4
                .configs
                .contains_key(&declaration)
            {
                let id = self.av2_declaration(draft, &record, location, &desc.config)?;
                draft
                    .container_configs
                    .mp4
                    .av2_declarations
                    .insert(id, declaration);
                id
            } else {
                declaration
            };
            self.config = Some((record.source.generation, active));
            record.config = Some(active);
        }
        let state = self.av2.as_mut().expect("bound AV2 description");
        let sap_error = sap.and_then(|groups| {
            groups
                .validate_av2(state.assembler.operating_point_scope(&tu).as_ref())
                .err()
        });
        let mut property_error = None;
        let mut pixel_error = None;
        let direct = match state.direct.observe(&tu) {
            Ok(layer) => {
                record.av2_direct_layer = layer.physical(&tu);
                if state.file_only
                    && let Some(physical) = record.av2_direct_layer
                {
                    if let Some(pixi) = &desc.pixi {
                        pixel_error = pixi.validate_direct(&tu, physical).err();
                    }
                    property_error = nclx(color)
                        .and_then(|color| color.map_or(Ok(()), |c| layer.validate_color(&tu, c)))
                        .err();
                }
                Some(layer)
            }
            Err(error) if desc.has_direct_properties || item.visual_group.is_some() => {
                property_error = Some(error);
                None
            }
            Err(_) => None,
        };
        // Prefer the more specific file diagnostic (notably MP4_AV2_PIXI).
        // A filtered transport view may also disagree across temporal layers.
        if pixel_error.is_none() && property_error.is_none() {
            property_error = conflict;
        }
        // An in-band declaration can change within one description. Never
        // pair the current pictures with evidence from a failed observation.
        let (binding, alpha_error) = match state.embedded_pairs(desc, &tu, direct) {
            Ok(Some(binding)) if draft.container_configs.mp4.av2_alpha.contains_key(&self.id) => {
                super::alpha::invalidate(draft, self.id);
                (
                    Some(binding),
                    Some(Mp4AdapterError::InvalidSampleTable(
                        "AV2 colour has both a separate and an embedded alpha association".into(),
                    )),
                )
            }
            Ok(binding) => (binding, None),
            Err(error) => (None, Some(error)),
        };
        let visual_error = validate_av2_sample_dimensions(&tu, desc.width, desc.height).err();
        sample.kind = if tu.is_closed_random_access() {
            FrameKind::VideoKey
        } else {
            FrameKind::VideoDelta
        };
        // Validate the original composition offset before any edit or
        // conversion to the movie clock, on both interpretation paths.
        // A projected point may exclude conflicting temporal metadata.
        // The original ctts still covers every layer, even in an empty projection.
        let clock_error = match (point, record.clock()) {
            (None, Some(clock)) => validate_av2_sample_clock(&tu, clock),
            (None, None) => validate_av2_temporal_points(&tu),
            (Some(_), Some(clock)) => validate_av2_composition_offset(&tu, clock),
            (Some(_), None) => Ok(()),
        }
        .err();
        sample.damaged |= clock_error.is_some();
        if visual_error.is_some()
            || alpha_error.is_some()
            || pixel_error.is_some()
            || clock_error.is_some()
            || property_error.is_some()
            || sap_error.is_some()
        {
            // The explicit end concerns coded history and its clock.
            // Keep container diagnostics visible without losing pictures.
            if strict && let Some(error) = clock_error {
                return Err(error).diagnose(AnalyzerError::InvalidRecord);
            }
            record.status = super::Mp4DescriptionStatus::Invalid;
        }
        if let Some(link) = draft.container_configs.mp4.av2_alpha.get_mut(&self.id)
            && let Some(plane) = &mut link.direct
            && (!desc.aligned_raster
                || mp4_adapter::track::validate_av2_paired_plane(
                    desc.pixi.as_ref(),
                    &tu,
                    link.role,
                )
                .is_err()
                || plane.observe(&tu).is_err())
        {
            link.direct = None;
        }
        let direct_pixels = record.av2_direct_layer.zip(desc.pixi.as_ref());
        let valid_pixels = pixel_error.is_none();
        let id =
            self.index_record_with_units(draft, record, sample, Some(Units::Sample(tu.obus())));
        let units = &draft.frames[id.0 as usize].sub_units;
        let first = *units.first().ok_or_else(|| {
            let record = &draft.container_configs.mp4.frames[&id];
            AnalyzerError::InvalidSampleSource {
                track_id: record.source.track_id,
                init: record.init.0,
            }
        })?;
        let associations = &mut draft.container_configs.mp4.embedded_alpha;
        if let Some(pairs) = binding {
            let binding = super::Mp4Av2EmbeddedAlpha::bind(pairs, &tu, units, desc.aligned_raster);
            associations.insert(id, super::alpha::EmbeddedAssociation::Resolved(binding));
        } else if alpha_error.is_some() {
            associations.insert(id, super::alpha::EmbeddedAssociation::Invalid);
        }
        if let Some(error) = alpha_error {
            inventory::issue(
                draft,
                packet,
                Some(id),
                "MP4_AV2_EMBEDDED_ALPHA",
                inventory::reason(&error),
            );
        }
        if let Some(error) = clock_error {
            inventory::issue(
                draft,
                packet,
                Some(id),
                "MP4_AV2_SAMPLE_CLOCK",
                inventory::reason(&error),
            );
        }
        if let Some(error) = sap_error {
            inventory::sap_issue(draft, packet, Some(id), track_id, error);
        }
        if let Some(error) = property_error {
            inventory::issue(
                draft,
                packet,
                Some(id),
                "MP4_AV2_INVALID",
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
                inventory::reason(&error),
            );
        }
        let state = self.av2.as_mut().expect("bound AV2 description");
        for (&sub, obu) in draft.frames[id.0 as usize].sub_units.iter().zip(tu.obus()) {
            state.origins.insert(obu.offset, sub);
        }
        if let Some(old) = previous {
            state.deferred = Some(Box::new(old.close(complete)?));
        }
        let origin = |offset| state.origins.get(&offset).copied();
        let choice = state
            .selector
            .as_mut()
            .map(|cursor| {
                cursor
                    .select(
                        &mut draft.container_configs.video_assembly,
                        &draft.sub_units,
                        &state.assembler,
                        &tu,
                        origin,
                    )
                    .map(|(_, selected)| selected)
            })
            .transpose()?;
        let group = Av2Group {
            full: &tu,
            selected: choice.as_ref(),
        };
        state.samples += 1;
        let Some(projected) = group.unit() else {
            state.retain_origins();
            return Ok(id);
        };
        if choice.is_some() {
            validate_av2_temporal_points(projected).diagnose(AnalyzerError::InvalidRecord)?;
        }
        let added = draft
            .container_configs
            .video_assembly
            .attach_av2(
                &draft.sub_units,
                first,
                group,
                &mut state.order,
                state.deferred.take().map(|old| old.into_output()),
                origin,
            )
            .ok_or_else(|| {
                let record = &draft.container_configs.mp4.frames[&id];
                AnalyzerError::InvalidSampleSource {
                    track_id: record.source.track_id,
                    init: record.init.0,
                }
            })?;
        if let Some((physical, pixi)) = direct_pixels
            && let Some(plane) = direct_auxiliary(pixi)
        {
            // Keep sparse or renumbered streams separate. A depth or opacity
            // component in a multi-plane image cannot classify the whole image.
            for (index, frame) in added.clone().zip(projected.frames()) {
                let header = frame.header();
                let sequence = &frame.config().syntax().prefix;
                if (header.xlayer_id(), header.mlayer_id()) != physical {
                    continue;
                }
                let role = if !valid_pixels && pixi.validate_layer(frame).is_err() {
                    // A grid or precision mismatch proves no role. A valid
                    // channel contradicting a signalled LCR is ambiguous.
                    if pixi.validate_sequence(sequence).is_err() {
                        continue;
                    }
                    AuxiliaryPlane::Conflicting
                } else if sequence.chroma_format_idc == Av2ChromaFormat::Monochrome {
                    plane
                } else {
                    continue;
                };
                draft
                    .container_configs
                    .video_assembly
                    .bind_av2_plane(index, role);
            }
        }
        // The creation of the physical sample above precedes this commit.
        // Only a complete, supported and independently decodable TU can
        // promote the track, irrespective of stss and sample flags.
        if projected.decode_step() == codec_av2::assembly::Av2DecodeStep::Restart
            && !draft.frames[id.0 as usize].is_corrupted
            && draft.container_configs.video_assembly.frames()[added.start].reconstruction_supported
            && let Some(info) = &mut draft.tracks[self.id.0 as usize].container_info
        {
            let caps = &mut info.capabilities;
            caps.preview_compatible = caps.demux_supported && caps.indexed && caps.reason.is_none();
        }
        state.retain_origins();
        Ok(id)
    }
}
