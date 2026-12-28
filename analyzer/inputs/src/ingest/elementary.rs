//! NAL, OBU and IVF records own the original bytes. Only committed codec
//! assemblies establish picture boundaries, configuration and output syntax.
use std::{ops::Range, sync::Arc};

use codec_av2::{
    assembly::{
        Av2ImplicitOutputs, Av2Output, Av2OutputOrder, Av2RandomAccess, Av2TemporalAssembler,
        Av2TemporalUnit,
    },
    errors::Av2CodecError,
    obu::{Av2Obu, Av2ObuHeader, Av2ObuType},
};
use codec_vvc::{
    VvcAccessUnit, VvcAccessUnitAssembler, VvcAnnexB, VvcApsType, VvcNalUnit, VvcNaluType,
    VvcRandomAccess, VvcSyntax,
};
use wire_codec::{
    WireDecode,
    nalu::{find_annexb_nalu_ranges, has_annexb_prefix},
};
use yams_diagnostics::Diagnostic;

use super::IngestDraft;
use crate::{
    AnalysisSession, AnalyzerError, AnalyzerResult, ByteSource, CodecKind, FrameId, FrameKind,
    IndexObserver, IndexPhase, InspectTarget, MediaFrame, MediaTrack, PacketId, PacketRecord,
    RecordContext, SnapshotVec, SubUnit, SubUnitId, SubUnitKind, TrackCapabilities,
    TrackCapabilityReason, TrackId, TrackKind, codecs,
    index::BuiltinSession,
    presentation::{
        ActionKind, Configuration, ConfigurationCause, ConfigurationId, MissingDependency,
        PictureLayer, PictureOutput, PresentationIndex,
    },
    targets, video,
};

/// Syntax decisions in decoding order. Neither POC nor an order hint is a clock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FrameSyntax {
    Vvc {
        access: VvcRandomAccess,
        layer: PictureLayer,
        poc_lsb: u16,
        output_flag: Option<bool>,
        /// Active VPS (if any), SPS, PPS and the available APS snapshot.
        /// A container may not expose the parameter set origins.
        parameters: Option<Arc<[SubUnitId]>>,
    },
    Av2 {
        access: Av2RandomAccess,
        header: Av2ObuHeader,
        output: Av2Output,
        order_hint: Option<u16>,
        existing_slot: Option<u8>,
        sequence: SubUnitId,
        multi_frame: Option<SubUnitId>,
    },
}

/// A VVC picture or an AV2 frame instruction. Both ranges are indices into
/// session.sub_units, never byte offsets. One TU may contain several frames,
/// and a frame's units may occupy disjoint IVF payloads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrameAssembly {
    /// Physical record containing the first VCL NAL or frame-bearing OBU.
    pub record: FrameId,
    /// Entire access unit (VVC) or temporal unit (AV2), including delimiters.
    pub group: Range<usize>,
    /// From the picture header or first slice through the final coded unit.
    pub coded: Range<usize>,
    pub display_size: Option<(u32, u32)>,
    pub syntax: FrameSyntax,
}

/// Only identifiers and syntax decisions survive ingestion. Payloads, codec
/// state and parser allocations stay with their respective owners.
#[derive(Debug, Clone, Default)]
pub struct AssemblyIndex {
    frames: SnapshotVec<FrameAssembly>,
    // First coded OBU of the trigger -> first coded OBUs of earlier pictures.
    implicit: imbl::HashMap<SubUnitId, Av2ImplicitOutputs<SubUnitId>>,
}

pub fn assemblies(session: &AnalysisSession) -> Option<&AssemblyIndex> {
    Some(&session.builtin()?.container_configs.video_assembly)
}

impl AssemblyIndex {
    pub fn frames(&self) -> &SnapshotVec<FrameAssembly> {
        &self.frames
    }

    /// Every frame in the AU/TU containing this physical NAL or OBU.
    pub fn for_unit(&self, id: SubUnitId) -> impl Iterator<Item = &FrameAssembly> {
        let i = id.0 as usize;
        let start = self.frames.partition_point(|f| f.group.end <= i);
        self.frames
            .range(start..)
            .take_while(move |f| f.group.start <= i)
    }

    pub fn for_record(&self, id: FrameId) -> impl Iterator<Item = &FrameAssembly> {
        let start = self.frames.partition_point(|f| f.record < id);
        self.frames
            .range(start..)
            .take_while(move |f| f.record == id)
    }

    /// Match the picture header and all slices against the actual NALs.
    /// Transport framing can retain additional AUDs and parameter sets,
    /// and an individual NAL may occupy several disjoint packet fragments.
    pub(crate) fn attach_vvc<T>(
        &mut self,
        units: &SnapshotVec<SubUnit>,
        group: Range<usize>,
        au: &VvcAccessUnit<T>,
    ) -> Option<()> {
        if group.is_empty()
            || group.end > units.len()
            || self
                .frames
                .last()
                .is_some_and(|f| f.group.end > group.start)
        {
            return None;
        }
        let mut expected = au
            .units()
            .iter()
            .map(|(nal, _)| nal.header().nal_unit_type)
            .filter(|ty| ty.is_vcl() || *ty == VvcNaluType::PhNut);
        let mut record = None;
        let mut header = None;
        let mut end = None;
        for (index, unit) in group.clone().zip(units.range(group.clone())) {
            let SubUnitKind::Tagged {
                schema: crate::units::VVC_NALU,
                code,
            } = unit.kind
            else {
                return None;
            };
            let ty = VvcNaluType::try_from(code).ok()?;
            if ty.is_vcl() || ty == VvcNaluType::PhNut {
                if expected.next() != Some(ty) {
                    return None;
                }
                header.get_or_insert(index);
                if ty.is_vcl() {
                    record.get_or_insert(unit.frame_id);
                    end = Some(index + 1);
                }
            }
        }
        let record = record?;
        if expected.next().is_some() || self.frames.last().is_some_and(|f| f.record > record) {
            return None;
        }
        let ph = au.picture_header();
        self.frames.push(FrameAssembly {
            record,
            group,
            coded: header?..end?,
            display_size: Some((au.config().width(), au.config().height())),
            syntax: FrameSyntax::Vvc {
                access: au.random_access(),
                layer: PictureLayer {
                    temporal: au.temporal_id(),
                    spatial: au.layer_id().get(),
                },
                poc_lsb: ph.ph_pic_order_cnt_lsb,
                output_flag: ph.ph_pic_output_flag,
                parameters: None,
            },
        });
        Some(())
    }

    /// Call immediately after attaching a VVC AU. The transport owns the
    /// mapping from each assembler input index to its physical NAL and the
    /// lifetime of the parameter origins for this track and discontinuity.
    pub(crate) fn bind_vvc_origins<T>(
        &mut self,
        origins: &mut VvcOrigins,
        au: &VvcAccessUnit<T>,
        origin: impl Fn(usize) -> SubUnitId,
    ) {
        if let Some(FrameAssembly {
            syntax: FrameSyntax::Vvc { parameters, .. },
            ..
        }) = self.frames.last_mut()
        {
            *parameters = origins.bind(au, origin);
        }
    }

    /// Attach a codec-validated TU in record order. Container readers can
    /// supply externally delimited samples and configuration OBUs in a
    /// different part of the file. No synthetic delimiter or clock is added.
    /// Missing or inconsistent physical origins reject the entire attachment.
    pub(crate) fn attach_av2(
        &mut self,
        units: &SnapshotVec<SubUnit>,
        first: SubUnitId,
        tu: &Av2TemporalUnit,
        order: &mut Av2OutputOrder<SubUnitId>,
        origin: impl Fn(usize) -> Option<SubUnitId>,
    ) -> Option<Range<usize>> {
        let start = first.0 as usize;
        let group = start..start.checked_add(tu.obus().len())?;
        if group.end > units.len()
            || self.frames.last().is_some_and(|f| f.group.end > start)
            || !units
                .range(group.clone())
                .zip(tu.obus())
                .all(|(unit, obu)| {
                    unit.byte_range == obu.range()
                        && unit.kind == av2_kind(obu.obu.header().obu_type)
                })
        {
            return None;
        }
        let parameter = |offset: usize, obu: &Av2Obu| {
            let id = origin(offset)?;
            let source = units.get(id.0 as usize)?;
            (source.byte_range == (offset..offset.checked_add(obu.encoded_len())?)
                && source.kind == av2_kind(obu.header().obu_type))
            .then_some(id)
        };
        let begin = self.frames.len();
        for frame in tu.frames() {
            let range = frame.obu_range();
            let coded = start + range.start..start + range.end;
            let record = units[coded.start].frame_id;
            let config = frame.config();
            let Some(sequence) = parameter(config.sequence_offset(), config.sequence()) else {
                self.frames.split_off(begin);
                return None;
            };
            let multi_frame = config
                .multi_frame_offset()
                .zip(config.multi_frame())
                .and_then(|(offset, obu)| parameter(offset, obu));
            if multi_frame.is_some() != config.multi_frame().is_some()
                || self.frames.last().is_some_and(|f| f.record > record)
            {
                self.frames.split_off(begin);
                return None;
            }
            self.frames.push(FrameAssembly {
                record,
                group: group.clone(),
                coded,
                display_size: frame.display_size(),
                syntax: FrameSyntax::Av2 {
                    access: tu.random_access(),
                    header: frame.header(),
                    output: frame.output(),
                    order_hint: frame.info().order_hint.or(frame.info().sef_order_hint),
                    existing_slot: frame.info().frame_to_show_map_idx,
                    sequence,
                    multi_frame,
                },
            });
        }
        // Commit output state only after the entire TU has physical origins.
        if self.frames.len() == begin + 1 {
            let trigger = units[self.frames[begin].coded.start].id;
            if let Some(outputs) = order.observe(tu, trigger)
                && (!outputs.before.is_empty() || !outputs.after.is_empty())
            {
                self.implicit.insert(trigger, outputs);
            }
        } else {
            order.reset();
        }
        Some(begin..self.frames.len())
    }

    pub(crate) fn project(&self, record: RecordContext<'_>, graph: &mut PresentationIndex) {
        let frame = record.frame;
        if self.frames.is_empty()
            || (frame.codec != codecs::VVC && frame.codec != codecs::AV2)
            || frame.is_corrupted
            || matches!(record.projected, Some(Err(_)))
        {
            return;
        }
        let mut all_hidden = None;
        for assembled in self.for_record(frame.id) {
            let (layer, config, output, slot) = match assembled.syntax {
                FrameSyntax::Vvc {
                    layer,
                    output_flag,
                    ref parameters,
                    ..
                } => {
                    // Output intention alone does not identify a DPB output event.
                    let config = parameters
                        .as_ref()
                        .map(|origins| configuration(graph, record, origins.iter().copied()));
                    let output = if output_flag == Some(false) {
                        PictureOutput::Hidden
                    } else {
                        PictureOutput::Unknown
                    };
                    (layer, config, output, None)
                }
                FrameSyntax::Av2 {
                    header,
                    sequence,
                    multi_frame,
                    output,
                    existing_slot,
                    ..
                } => {
                    // An IVF tick belongs to its record, even when a TU spans
                    // multiple records or several TUs share that one tick.
                    if record.format == crate::formats::IVF {
                        graph.unbind_display_time(frame.id);
                    }
                    let origins = std::iter::once(sequence).chain(multi_frame);
                    let config = configuration(graph, record, origins);
                    let layer = PictureLayer {
                        temporal: header.tlayer_id(),
                        spatial: header.mlayer_id(),
                    };
                    let output = match output {
                        Av2Output::Immediate => PictureOutput::Immediate,
                        Av2Output::Implicit => PictureOutput::Implicit,
                        Av2Output::NotOutput => PictureOutput::Hidden,
                        Av2Output::ShowExisting => PictureOutput::Unknown,
                    };
                    (layer, Some(config), output, existing_slot)
                }
            };
            *all_hidden.get_or_insert(true) &= output == PictureOutput::Hidden;
            let units = record
                .units
                .range(assembled.coded.clone())
                .filter(|u| picture_input(u.kind))
                .map(|u| u.id)
                .collect();
            if let Some(slot) = slot {
                // The slot selector is known. No reference buffer was executed
                // to prove its contents or even that the slot is empty.
                graph.push(
                    frame.id,
                    frame.track_id,
                    config,
                    ActionKind::ShowExisting { slot },
                    units,
                );
                continue;
            }
            let action = graph.push(
                frame.id,
                frame.track_id,
                config,
                ActionKind::Unresolved(MissingDependency::MissingPayload),
                units,
            );
            if let Some(batch) = self.implicit.get(&record.units[assembled.coded.start].id) {
                let resolve = |ids: &[SubUnitId]| {
                    ids.iter()
                        .map(|&id| {
                            let prior = graph.action_for_unit(id)?;
                            let ActionKind::Reconstruct(picture) = prior.kind else {
                                return None;
                            };
                            (prior.track == frame.track_id
                                && graph.picture(picture)?.output == PictureOutput::Implicit)
                                .then_some(picture)
                        })
                        .collect::<Option<Vec<_>>>()
                };
                if let (Some(before), Some(after)) = (resolve(&batch.before), resolve(&batch.after))
                {
                    graph.complete_with_implicit_outputs(
                        action,
                        Some(layer),
                        output,
                        &before,
                        &after,
                    );
                    continue;
                }
            }
            graph.complete_with_output(action, Some(layer), output);
        }
        // A tile or slice tail can be in a different physical record. Only
        // suppress that record if the entire record belongs to a known group
        // and at least one coded input continues an earlier picture.
        let continuation = || {
            let (Some(&first), Some(&last)) = (frame.sub_units.first(), frame.sub_units.last())
            else {
                return false;
            };
            self.for_unit(first)
                .next()
                .is_some_and(|f| f.group.contains(&(last.0 as usize)))
                && frame.sub_units.iter().any(|&u| {
                    graph.action_for_unit(u).is_some_and(|action| {
                        action.record < frame.id
                            && matches!(action.kind, ActionKind::Reconstruct(_))
                    })
                })
        };
        // An unassembled prefix or tail may have its own output. Its raw
        // units cannot inherit an adjacent picture's hidden state.
        let hidden_record = all_hidden == Some(true)
            && frame
                .sub_units
                .iter()
                .all(|&u| self.for_unit(u).next().is_some());
        if hidden_record || (all_hidden.is_none() && continuation()) {
            graph.no_display(frame.id);
        }
    }
}

fn av2_kind(ty: Av2ObuType) -> SubUnitKind {
    SubUnitKind::Tagged {
        schema: crate::units::AV2_OBU,
        code: ty.as_u8(),
    }
}

fn picture_input(kind: SubUnitKind) -> bool {
    match kind {
        SubUnitKind::Tagged {
            schema: crate::units::VVC_NALU,
            code,
        } => VvcNaluType::try_from(code).is_ok_and(|ty| ty.is_vcl() || ty == VvcNaluType::PhNut),
        SubUnitKind::Tagged {
            schema: crate::units::AV2_OBU,
            code,
        } => Av2ObuType::try_from(code).is_ok_and(Av2ObuType::is_frame),
        _ => false,
    }
}

fn configuration(
    graph: &mut PresentationIndex,
    record: RecordContext<'_>,
    origins: impl Iterator<Item = SubUnitId> + Clone,
) -> ConfigurationId {
    let frame = record.frame;
    let active = graph
        .configurations()
        .iter()
        .rev()
        .find(|c| c.track == frame.track_id);
    if let Some(id) = active
        .filter(|active| active.units.iter().copied().eq(origins.clone()))
        .map(|active| active.id)
    {
        if graph.actions_for_record(frame.id).next().is_none() {
            graph.set_sample_configuration(frame.id, Some(id));
        }
        return id;
    }
    // Container generations belong to their description. Elementary
    // generations advance on this track only, independent of other tracks.
    let generation = record.description.map_or_else(
        || active.map_or(0, |c| c.generation + 1),
        |description| description.generation,
    );
    let id = graph.configure(|id| Configuration {
        id,
        track: frame.track_id,
        record: frame.id,
        cause: ConfigurationCause::InBand,
        description: record.description.map(|d| d.index),
        generation,
        previous: None,
        units: origins.clone().collect(),
    });
    let declared = origins
        .filter(|&u| graph.action_for_unit(u).is_none())
        .collect();
    graph.push(
        frame.id,
        frame.track_id,
        Some(id),
        ActionKind::Configure(id),
        declared,
    );
    id
}

pub(super) fn capabilities(codec: &CodecKind) -> Box<TrackCapabilities> {
    Box::new(TrackCapabilities {
        discovered: true,
        demux_supported: true,
        // Upgraded only when a complete coded picture has been established.
        indexed: false,
        syntax_inspectable: true,
        preview_compatible: false,
        reason: Some(TrackCapabilityReason::NoPreviewDecoder {
            codec: codec.clone(),
        }),
    })
}

pub(super) fn vvc(
    source: &ByteSource,
    observer: &mut dyn IndexObserver,
) -> AnalyzerResult<IngestDraft> {
    let data = source.as_slice();
    if data.is_empty() {
        return Err(AnalyzerError::EmptyInput("VVC"));
    }
    if !has_annexb_prefix(data) {
        return Err(AnalyzerError::MissingNalUnits { bytes: data.len() });
    }
    let mut stream = Stream::new(source, codecs::VVC, "VVC Annex-B", targets::ANNEX_B);
    let mut assembler = VvcAccessUnitAssembler::default();
    let mut origins = VvcOrigins::default();
    for (mut packet, payload) in find_annexb_nalu_ranges(data) {
        // The splitter puts leading_zero_8bits before the first start code.
        // Retain them on that first packet so every byte remains addressable.
        if stream.draft.packets.is_empty() {
            packet.start = 0;
        }
        stream.record(packet, payload, observer)?;
        let draft = &mut stream.draft;
        let frame = draft.frames.last().expect("indexed NAL record");
        if frame.is_corrupted || frame.sub_units.is_empty() {
            assembler.reset();
            origins = VvcOrigins::default();
            continue;
        }
        let id = frame.sub_units[0];
        let bytes = source.slice_bytes(frame.payload_range.clone())?;
        let result = VvcNalUnit::decode_exact(bytes).and_then(|nal| {
            // A new PH can delimit a valid picture and then fail to select
            // its own PPS. Commit the prefix before resolving the new NAL.
            match assembler.finish_before(&nal) {
                Ok(Some(au)) => commit_vvc(draft, au, &mut origins),
                Ok(None) => {}
                Err(error) => {
                    // The failed flush reset the assembler without consuming
                    // this NAL, which can still start an independent AU.
                    origins = VvcOrigins::default();
                    if let Some(previous) = id.0.checked_sub(1) {
                        unresolved(draft, SubUnitId(previous), &error);
                    }
                }
            }
            assembler.push(nal, id)
        });
        match result {
            Ok(Some(au)) => commit_vvc(draft, au, &mut origins),
            Ok(None) => {}
            Err(error) => {
                assembler.reset();
                origins = VvcOrigins::default();
                unresolved(draft, id, &error);
            }
        }
    }
    match assembler.finish() {
        Ok(Some(au)) => commit_vvc(&mut stream.draft, au, &mut origins),
        Ok(None) => {}
        Err(error) => {
            if let Some(id) = stream.draft.sub_units.last().map(|u| u.id) {
                unresolved(&mut stream.draft, id, &error);
            }
        }
    }
    finalize(&mut stream.draft);
    Ok(stream.draft)
}

pub(super) fn av2(
    source: &ByteSource,
    observer: &mut dyn IndexObserver,
) -> AnalyzerResult<IngestDraft> {
    let data = source.as_slice();
    if data.is_empty() {
        return Err(AnalyzerError::EmptyInput("AV2"));
    }
    let mut stream = Stream::new(source, codecs::AV2, "AV2 OBU", targets::AV2_OBU);
    let mut assembler = Av2Index::default();
    let mut start = 0;
    while start < data.len() {
        let end = start + video::av2_unit_len(&data[start..]);
        stream.record(start..end, start..end, observer)?;
        assembler.record(source, &mut stream.draft)?;
        start = end;
    }
    assembler.finish(&mut stream.draft);
    Ok(stream.draft)
}

// An unsupported dependency is not evidence that the physical NAL/OBU
// itself was malformed. Preserve its inspection label and the safe reason.
fn unresolved(draft: &mut IngestDraft, id: SubUnitId, error: &impl Diagnostic) {
    let unit = &mut draft.sub_units[id.0 as usize];
    let code = error
        .diagnostic()
        .map_or("unresolved", |reason| reason.code());
    unit.label.push_str(&format!(" (assembly: {code})"));
    let frame = &mut draft.frames[unit.frame_id.0 as usize];
    if frame.sub_units.len() == 1 {
        frame.summary.clone_from(&unit.label);
    }
}

fn dimensions(draft: &mut IngestDraft, size: Option<(u32, u32)>) {
    let track = &mut draft.tracks[0];
    if let Some((width, height)) = size.filter(|_| track.width.is_none()) {
        track.width = Some(width);
        track.height = Some(height);
    }
}

// The codec chooses the active parameter sets. Keep only one physical
// coordinate per parameter-set identity, never a second parser or PS payload.
#[derive(Debug, Clone, PartialEq, Eq)]
enum VvcParameter {
    Set(VvcNaluType, u8),
    Aps(VvcApsType, u8),
}

impl VvcParameter {
    fn key(nal: &VvcNalUnit) -> Option<Self> {
        let id = nal.parameter_set_id()?;
        Some(match nal.syntax() {
            VvcSyntax::Aps(aps) => Self::Aps(aps.aps_params_type, id),
            _ => Self::Set(nal.header().nal_unit_type, id),
        })
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct VvcOrigins {
    positions: Vec<(VvcParameter, SubUnitId)>,
    active: Arc<[SubUnitId]>,
}

impl VvcOrigins {
    fn observe<T>(&mut self, units: &[(VvcNalUnit, T)], origin: impl Fn(usize) -> SubUnitId) {
        for (index, (nal, _)) in units.iter().enumerate() {
            let Some(key) = VvcParameter::key(nal) else {
                continue;
            };
            let id = origin(index);
            if let Some((_, position)) = self.positions.iter_mut().find(|(k, _)| *k == key) {
                *position = id;
            } else {
                self.positions.push((key, id));
            }
        }
    }

    fn bind<T>(
        &mut self,
        au: &VvcAccessUnit<T>,
        origin: impl Fn(usize) -> SubUnitId,
    ) -> Option<Arc<[SubUnitId]>> {
        let slice = au
            .units()
            .iter()
            .position(|(n, _)| n.header().nal_unit_type.is_vcl())?;
        let (prefix, rest) = au.units().split_at(slice);
        self.observe(prefix, &origin);
        let selected = self.selected(au.config());
        // A suffix APS cannot supply the picture that preceded it.
        self.observe(rest, |index| origin(slice + index));
        selected
    }

    fn selected(&mut self, cfg: &codec_vvc::VvcConfig) -> Option<Arc<[SubUnitId]>> {
        let sources = || {
            cfg.vps()
                .into_iter()
                .chain([cfg.sps(), cfg.pps()])
                .chain(cfg.aps())
                .map(|nal| {
                    let key = VvcParameter::key(nal)?;
                    self.positions
                        .iter()
                        .find(|(k, _)| *k == key)
                        .map(|(_, id)| *id)
                })
        };
        if !sources().eq(self.active.iter().copied().map(Some)) {
            self.active = sources().collect::<Option<Arc<_>>>()?;
        }
        Some(self.active.clone())
    }
}

fn commit_vvc(draft: &mut IngestDraft, au: VvcAccessUnit<SubUnitId>, origins: &mut VvcOrigins) {
    let units = au.units();
    let group = units[0].1.0 as usize..units[units.len() - 1].1.0 as usize + 1;
    let assembly = &mut draft.container_configs.video_assembly;
    if assembly.attach_vvc(&draft.sub_units, group, &au).is_none() {
        return;
    }
    assembly.bind_vvc_origins(origins, &au, |i| units[i].1);
    let picture = assembly.frames.last().expect("attached VVC picture");
    let frame = &mut draft.frames[picture.record.0 as usize];
    frame.kind = if au.can_start_stream() {
        FrameKind::VideoKey
    } else {
        FrameKind::VideoDelta
    };
    let size = picture.display_size;
    dimensions(draft, size);
}

fn unit_at(units: &SnapshotVec<SubUnit>, offset: usize) -> Option<SubUnitId> {
    let i = units.partition_point(|u| u.byte_range.start < offset);
    units
        .get(i)
        .filter(|u| u.byte_range.start == offset)
        .map(|u| u.id)
}

/// The same assembler spans raw OBUs and successive IVF payloads. A physical
/// record boundary is not a flush. Only the codec delimiter or EOF can commit.
#[derive(Default)]
pub(super) struct Av2Index {
    assembler: Av2TemporalAssembler,
    order: Av2OutputOrder<SubUnitId>,
}

impl Av2Index {
    fn reset(&mut self) {
        self.assembler.reset();
        self.order.reset();
    }

    pub(super) fn record(
        &mut self,
        source: &ByteSource,
        draft: &mut IngestDraft,
    ) -> AnalyzerResult<()> {
        let frame = draft.frames.last().expect("indexed AV2 record");
        let damaged = frame.is_corrupted;
        let end = draft.sub_units.len();
        for i in end - frame.sub_units.len()..end {
            let unit = &draft.sub_units[i];
            if !matches!(
                unit.kind,
                SubUnitKind::Tagged {
                    schema: crate::units::AV2_OBU,
                    ..
                }
            ) {
                // The syntax reader retained a broken OBU or an unexamined tail.
                self.reset();
                continue;
            }
            let id = unit.id;
            let offset = unit.byte_range.start;
            let bytes = source.slice_bytes(unit.byte_range.clone())?;
            let obu = match Av2Obu::decode_exact(bytes) {
                Ok(obu) => obu,
                Err(error) => {
                    self.reset();
                    unresolved(draft, id, &error);
                    continue;
                }
            };
            let result = self.assembler.push(offset, obu);
            self.result(draft, id, result);
        }
        if damaged {
            // A truncated last payload can still begin with the delimiter
            // that completed the preceding, undamaged TU.
            self.reset();
        }
        Ok(())
    }

    pub(super) fn finish(mut self, draft: &mut IngestDraft) {
        if let Some(id) = draft.sub_units.last().map(|u| u.id) {
            let result = self.assembler.finish();
            self.result(draft, id, result);
        }
        finalize(draft);
    }

    fn result(
        &mut self,
        draft: &mut IngestDraft,
        trigger: SubUnitId,
        result: Result<Option<Av2TemporalUnit>, Av2CodecError>,
    ) {
        match result {
            Ok(Some(tu)) => commit_av2(draft, tu, &mut self.order),
            Ok(None) => {}
            Err(error) => {
                // On a failed delimiter push the assembler already retained
                // that delimiter for the next TU. Do not discard it again.
                self.order.reset();
                let failed = error
                    .assembly_offset()
                    .and_then(|offset| unit_at(&draft.sub_units, offset));
                unresolved(draft, failed.unwrap_or(trigger), &error);
            }
        }
    }
}

fn commit_av2(draft: &mut IngestDraft, tu: Av2TemporalUnit, order: &mut Av2OutputOrder<SubUnitId>) {
    let units = &draft.sub_units;
    let first = unit_at(units, tu.obus()[0].offset).expect("indexed delimiter");
    let last = units[first.0 as usize + tu.obus().len() - 1].frame_id;
    if draft.frames[last.0 as usize].is_corrupted {
        order.reset();
        return;
    }
    let Some(added) =
        draft
            .container_configs
            .video_assembly
            .attach_av2(units, first, &tu, order, |offset| unit_at(units, offset))
    else {
        order.reset();
        return;
    };
    dimensions(draft, tu.display_size());
    for (i, (frame, index)) in tu.frames().iter().zip(added).enumerate() {
        let assembled = &draft.container_configs.video_assembly.frames[index];
        let row = &mut draft.frames[assembled.record.0 as usize];
        if row.kind == FrameKind::Unit && frame.output() != Av2Output::ShowExisting {
            // An access point later in an IVF record cannot make the whole
            // record independently restartable, nor can a fragmented prefix.
            let aligned = draft.container_configs.ivf.header.is_none()
                || row.sub_units.first() == Some(&first);
            row.kind = if i == 0 && aligned && tu.is_closed_random_access() {
                FrameKind::VideoKey
            } else {
                FrameKind::VideoDelta
            };
        }
    }
}

fn finalize(draft: &mut IngestDraft) {
    let mut gop = 0u32;
    let mut indexed = false;
    for row in draft.frames.iter_mut() {
        if row.kind == FrameKind::VideoKey {
            gop = gop.saturating_add(1);
        }
        indexed |= matches!(row.kind, FrameKind::VideoKey | FrameKind::VideoDelta);
        row.gop_index = gop;
    }
    if let Some(caps) = draft.container_configs.video_track.as_deref_mut() {
        caps.indexed = indexed;
    }
}

struct Stream<'a> {
    source: &'a ByteSource,
    draft: IngestDraft,
    reader: video::Track,
    target: InspectTarget,
    label: &'static str,
}

impl<'a> Stream<'a> {
    fn new(
        source: &'a ByteSource,
        codec: CodecKind,
        label: &'static str,
        target: InspectTarget,
    ) -> Self {
        let mut draft = IngestDraft::default();
        draft.container_configs.video_track = Some(capabilities(&codec));
        draft.tracks.push(MediaTrack {
            id: TrackId(0),
            kind: TrackKind::Video,
            codec,
            label: label.to_owned(),
            timescale: 0,
            decoder_config: None,
            width: None,
            height: None,
            sample_rate: None,
            channels: None,
            source_track_id: None,
            init_packet: None,
            container_info: None,
        });
        Self {
            source,
            draft,
            reader: video::Track::default(),
            target,
            label,
        }
    }

    fn record(
        &mut self,
        packet: Range<usize>,
        payload: Range<usize>,
        observer: &mut dyn IndexObserver,
    ) -> AnalyzerResult<()> {
        observer.checkpoint(IndexPhase::Reading {
            offset: packet.start,
            bytes: self.source.as_slice().len(),
        })?;
        let draft = &mut self.draft;
        let index = draft.frames.len();
        let id = FrameId(index as u32);
        let packet_id = PacketId(index as u32);
        let mut sub_units = Vec::new();
        let track = &mut draft.tracks[0];
        let result = self.reader.index(
            draft.container_configs.video.get(&track.codec),
            video::Packet {
                bytes: self.source.slice_bytes(payload.clone())?,
                start: payload.start,
                id,
                kind: FrameKind::Unit,
                framing: video::Framing::Unit,
                truncated: false,
                units: &mut draft.sub_units,
                children: &mut sub_units,
            },
        );
        let unit = sub_units
            .first()
            .and_then(|id| draft.sub_units.get(id.0 as usize));
        let missing_zero = payload.start - packet.start < VvcAnnexB::START_CODE_WITH_ZERO_BYTE_LEN
            && matches!(unit.map(|u| u.kind), Some(crate::SubUnitKind::Tagged {
                schema: crate::units::VVC_NALU, code
            }) if VvcNaluType::try_from(code).is_ok_and(|ty| ty.requires_zero_byte(index == 0)));
        let damaged = result.damaged || missing_zero;
        let summary = match unit {
            Some(u) if missing_zero => format!("{} (missing required zero_byte)", u.label),
            Some(u) => u.label.clone(),
            None => format!("Damaged {} ({}B)", self.label, payload.len()),
        };
        draft.packets.push(PacketRecord {
            id: packet_id,
            index,
            arrival_us: 0,
            protocol: self.label.to_owned(),
            seq: None,
            byte_range: packet.clone(),
            frame_id: Some(id),
            extra_frame_ids: Vec::new(),
            inspect_target: self.target,
            summary: summary.clone(),
        });
        draft.frames.push(MediaFrame {
            id,
            track_id: track.id,
            index,
            kind: result.kind,
            codec: track.codec.clone(),
            dts_ms: 0,
            pts_ms: 0,
            cts_ms: 0,
            duration_ms: None,
            byte_range: packet,
            payload_range: payload,
            gop_index: 0,
            sub_units,
            packet_ids: vec![packet_id],
            is_corrupted: damaged,
            is_error_propagated: false,
            summary,
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn av2_display_actions_preserve_container_suppression() {
        use crate::{
            SessionBuilder, SessionOrigin,
            formats::IVF,
            ingest::{RecordMetadata, ingest_source},
        };
        let bytes = include_bytes!("../../tests/svt-av2.ivf");
        let source = ByteSource::from_bytes("source.ivf", bytes.as_slice().into());
        let mut draft = ingest_source(&source, IVF).unwrap();
        // Project a container restriction over the existing temporal units.
        // The second one releases both immediate and deferred displays.
        draft.container_configs.project = Some(|_, _| {
            Some(RecordMetadata {
                sample: true,
                suppress_output: true,
                ..Default::default()
            })
        });
        let session = SessionBuilder::new(IVF, SessionOrigin::Recording)
            .finish(source, draft)
            .unwrap();
        let graph = session.presentation();
        for (id, count) in [(FrameId(0), 1), (FrameId(1), 2)] {
            assert_eq!(graph.displays_for_record(id).count(), count);
            assert_eq!(graph.has_display(id), Some(false));
        }
        let track = session.frames[0].track_id;
        assert_eq!(session.presentation_at_or_before(track, i64::MAX), None);
        assert_eq!(session.presentation_at_or_after(track, i64::MIN), None);
    }

    #[test]
    fn external_tu_uses_only_the_real_sample_and_the_selected_parameter_origin() {
        const IVF: &[u8] = include_bytes!("../../tests/svt-av2.ivf");
        // A file may put the configuration after the coded sample on disk
        // even though its description is indexed first.
        let mut assembler = Av2TemporalAssembler::default();
        let sequence = Av2Obu::decode_exact(&IVF[46..68]).unwrap();
        let clk = Av2Obu::decode_exact(&IVF[68..286]).unwrap();
        assembler
            .install_external_parameters(500, &[sequence])
            .unwrap();
        let tu = assembler.assemble_external_unit(68, vec![clk]).unwrap();
        let mut units = SnapshotVec::default();
        for (kind, byte_range) in [
            (Av2ObuType::SequenceHeader, 500..522),
            (Av2ObuType::ClosedLoopKey, 68..286),
        ] {
            units.push(SubUnit {
                id: SubUnitId(units.len() as u32),
                frame_id: FrameId(units.len() as u32),
                kind: av2_kind(kind),
                inspect_target: targets::AV2_OBU,
                byte_range,
                label: String::new(),
            });
        }
        let mut index = AssemblyIndex::default();
        let mut order = Av2OutputOrder::default();
        let first = SubUnitId(1);
        assert!(
            index
                .attach_av2(&units, first, &tu, &mut order, |_| None)
                .is_none()
        );
        assert!(
            index
                .attach_av2(&units, first, &tu, &mut order, |_| Some(first))
                .is_none()
        );
        assert!(index.frames().is_empty());
        let origin = |offset| (offset == 500).then_some(SubUnitId(0));
        assert_eq!(
            index.attach_av2(&units, first, &tu, &mut order, origin),
            Some(0..1)
        );
        let assembled = &index.frames()[0];
        assert_eq!(assembled.record, FrameId(1));
        assert_eq!(assembled.group, 1..2);
        assert_eq!(assembled.coded, 1..2);
        assert!(matches!(
            assembled.syntax,
            FrameSyntax::Av2 {
                sequence: SubUnitId(0),
                access: Av2RandomAccess::Closed,
                ..
            }
        ));
        assert!(index.for_unit(SubUnitId(0)).next().is_none());
        assert!(
            index
                .attach_av2(&units, first, &tu, &mut order, origin)
                .is_none()
        );
        assert_eq!(index.frames().len(), 1);
    }
}
