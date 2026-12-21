//! Map verified syntax and container evidence to the shared identities.
//! Each track owns its own sequence, open action and reference history.
use std::sync::Arc;

use analyzer_core::{RecordContext, SampleDescription};
use codec_av1::{
    av1c::Av1CodecConfigurationRecord,
    errors::{Av1CodecError, Av1CodecResult},
    frame::{Av1FrameAction, Av1FrameHeaderPrefix, Av1FrameType},
    headers::{
        FrameHeader, FrameSyntax, HeaderContext, frame_header_content, frame_id_expired,
        read_tile_group, validate_header_copy,
    },
    obu::{Av1Obu, Av1ObuType},
    seq::Av1SequenceHeader,
};
use codec_vp8::frame::Vp8FrameHeader;
use codec_vp9::header::{Vp9Frame, Vp9FrameHeaderKind};
use imbl::HashMap;
use tokio_util::bytes::Bytes;
use wire_codec::{ByteReader, WireCodecError, WireDecode, WireDecodeWith};

use crate::{
    AnalyzerResult, ByteSource, FrameId, FrameKind, MediaFrame, SubUnit, SubUnitId, SubUnitKind,
    TrackId,
    presentation::{
        ActionKind, Configuration, ConfigurationCause, ConfigurationId, DecodeActionId,
        MissingDependency, PictureId, PictureLayer, PresentationIndex, Restart,
    },
};

#[derive(Debug, Clone, Copy)]
struct Reference {
    picture: PictureId,
    showable: bool,
    key: bool,
    frame_id: Option<u16>,
    order_hint: Option<u8>,
}

#[derive(Debug, Clone)]
struct Slot {
    reference: Reference,
    // Several slots can refer to the same uncompressed header. The index
    // needs its syntax for subsequent frames, never its decoded pixels.
    header: Option<Arc<FrameHeader>>,
}

#[derive(Debug, Clone)]
struct CodedPicture {
    show: bool,
    refresh: u8,
    invalidate: u8,
    showable: bool,
    key: bool,
    frame_id: Option<u16>,
    order_hint: Option<u8>,
    header: Option<Arc<FrameHeader>>,
}

#[derive(Debug, Clone)]
struct OpenPicture {
    action: DecodeActionId,
    layer: Option<PictureLayer>,
    original: Bytes,
    next_tile: usize,
    // A complete header establishes the exact final tile. If only a
    // presentation prefix is available there is no grid to check, and
    // subsequent groups may still extend an already published action.
    pending: Option<(CodedPicture, Restart)>,
}

fn group_end(
    header: &FrameHeader,
    payload: Bytes,
    start: usize,
    combined: bool,
) -> Av1CodecResult<usize> {
    // Only the codec knows the group header and partition lengths. The
    // production index does not run an entropy decoder to skip a tile.
    read_tile_group(
        &mut ByteReader::from_bytes(payload),
        header,
        start,
        combined,
        |_, _, _| Ok(()),
    )
}

#[derive(Debug, Clone, Default)]
struct TrackState {
    epoch: Option<u64>,
    config: Option<ConfigurationId>,
    sequence: Option<Arc<Av1SequenceHeader>>,
    slots: [Option<Slot>; 8],
    open: Option<OpenPicture>,
    pending_configuration: bool,
}

impl TrackState {
    fn end_picture(&mut self, graph: &mut PresentationIndex) {
        if let Some(open) = self.open.take()
            && open.pending.is_some()
        {
            // Only a sample, picture or stream boundary makes a missing
            // payload definitive. The header may be in an earlier record.
            let record = graph.action(open.action).expect("open header").record;
            graph.set_restart(record, Restart::Damaged);
            self.slots.fill(None);
        }
    }

    fn reset_references(&mut self, graph: &mut PresentationIndex) {
        self.end_picture(graph);
        self.slots.fill(None);
    }

    fn refresh(&mut self, flags: u8, reference: Reference) {
        self.refresh_with_header(flags, reference, None);
    }

    fn refresh_with_header(
        &mut self,
        flags: u8,
        reference: Reference,
        header: Option<Arc<FrameHeader>>,
    ) {
        let next = Slot { reference, header };
        for (index, slot) in self.slots.iter_mut().enumerate() {
            if flags & (1 << index) != 0 {
                *slot = Some(next.clone());
            }
        }
    }

    // A cropped header or an unavailable reference can still establish
    // which slots expire. Apply this mask only when the picture completes.
    fn prefix_invalidations(
        &self,
        sequence: &Av1SequenceHeader,
        current: Option<u16>,
        hints: Option<[u8; 8]>,
    ) -> u8 {
        let mut mask = 0;
        for (i, slot) in self.slots.iter().enumerate() {
            let Some(Slot { reference, .. }) = slot else {
                continue;
            };
            if frame_id_expired(sequence, current, reference.frame_id)
                || hints.is_some_and(|h| reference.order_hint != Some(h[i]))
            {
                mask |= 1 << i;
            }
        }
        mask
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Producers {
    tracks: HashMap<TrackId, TrackState>,
    sequences: HashMap<ConfigurationId, Arc<Av1SequenceHeader>>,
}

impl Producers {
    pub(crate) fn finish(&mut self, graph: &mut PresentationIndex) {
        for (_, state) in self.tracks.iter_mut() {
            state.end_picture(graph);
        }
    }

    pub(crate) fn pending_start(&self, graph: &PresentationIndex) -> Option<usize> {
        self.tracks
            .values()
            .filter_map(|state| {
                let open = state.open.as_ref()?;
                open.pending.as_ref()?;
                Some(graph.action(open.action).expect("open header").record.0 as usize)
            })
            .min()
    }

    // An appended unit can extend the spans of a previously published
    // action even when it adds neither a picture nor a diagnostic.
    pub(crate) fn prefix_unchanged(
        &self,
        before: &PresentationIndex,
        after: &PresentationIndex,
    ) -> bool {
        self.tracks
            .values()
            .filter_map(|s| s.open.as_ref())
            .all(|open| {
                let old = before.action(open.action).expect("open header");
                after.action(open.action).is_some_and(|new| {
                    new.units.len() == old.units.len()
                        && new.kind == old.kind
                        && after.restart(old.record) == before.restart(old.record)
                })
            })
    }

    pub(crate) fn sequence(&self, id: ConfigurationId) -> Option<&Av1SequenceHeader> {
        self.sequences.get(&id).map(AsRef::as_ref)
    }

    pub(crate) fn observe(
        &mut self,
        graph: &mut PresentationIndex,
        record: RecordContext<'_>,
        consume: fn(&mut RecordProducer<'_>, &SubUnit) -> AnalyzerResult<()>,
    ) -> AnalyzerResult<Option<FrameId>> {
        let RecordContext {
            format,
            source,
            frame,
            description: metadata,
            epoch,
            sample: is_sample,
            ..
        } = record;
        let state = self.tracks.entry(frame.track_id).or_default();
        if state.epoch.is_some() && state.epoch != epoch {
            state.reset_references(graph);
        }
        state.epoch = epoch;
        if is_sample {
            let active = if metadata.is_some_and(|m| !m.has_configuration) {
                None
            } else {
                state.config
            };
            graph.set_sample_configuration(frame.id, active);
        }
        let mut producer = RecordProducer {
            state,
            graph,
            sequences: &mut self.sequences,
            frame,
            metadata,
            source,
            completed_key: None,
        };
        let units = || record.children();
        if frame.is_corrupted {
            producer.damage(frame.sub_units.clone());
            if frame.kind == FrameKind::Config || frame.codec == crate::codecs::AV1 {
                producer.state.sequence = None;
                producer.state.config = None;
            }
            return Ok(None);
        }
        if frame.kind == FrameKind::Config && format != crate::formats::AV1_OBU {
            if metadata.is_some_and(|r| r.in_band) {
                // Derived records have no byte range. Bind the actual parameter
                // units when the following sample arrives.
                producer.state.pending_configuration = true;
                return Ok(None);
            }
            producer.state.reset_references(producer.graph);
            producer.state.sequence = None;
            let cause = if metadata.is_some() {
                ConfigurationCause::Description
            } else {
                ConfigurationCause::SequenceHeader
            };
            // A mounted sequence or parameter set describes bytes already
            // owned by its configuration record. Never count them twice.
            let origins = match units().find(|u| {
                matches!(
                    u.kind,
                    crate::units::AVC_DECODER_CONFIG
                        | crate::units::HEVC_DECODER_CONFIG
                        | crate::units::AV1_DECODER_CONFIG
                )
            }) {
                Some(outer) => vec![outer.id],
                None => units()
                    .filter(|u| {
                        !matches!(
                            u.kind,
                            crate::units::AV1_SEQUENCE_HEADER | crate::units::FLV_TAG
                        )
                    })
                    .map(|u| u.id)
                    .collect(),
            };
            let id = producer.configure(cause, origins);
            if frame.codec == crate::codecs::AV1 {
                if let Some(unit) =
                    units().find(|unit| unit.kind == crate::units::AV1_SEQUENCE_HEADER)
                {
                    let raw = source.slice_bytes(unit.byte_range.clone())?;
                    if let Ok(sequence) = Av1SequenceHeader::parse_payload(&raw) {
                        producer.install(id, sequence);
                    }
                } else if let Some(unit) =
                    units().find(|unit| unit.kind == crate::units::AV1_DECODER_CONFIG)
                {
                    let raw = source.slice_bytes(unit.byte_range.clone())?;
                    if let Ok(Some(sequence)) = Av1CodecConfigurationRecord::decode_exact(raw)
                        .and_then(|record| record.parse_sequence_header())
                    {
                        producer.install(id, sequence);
                    }
                }
            }
            return Ok(None);
        }
        if std::mem::take(&mut producer.state.pending_configuration) {
            let origins = units()
                .filter(|u| crate::index::parameters::is_parameter_unit(&u.kind))
                .map(|u| u.id)
                .collect();
            producer.configure(ConfigurationCause::InBand, origins);
        }
        if frame.kind == FrameKind::Unit {
            if metadata.is_some_and(|m| !m.supported) {
                producer.state.reset_references(producer.graph);
                return Ok(None);
            }
            if frame.codec == crate::codecs::AV1 {
                producer.graph.no_display(frame.id);
            }
        }
        for unit in units() {
            consume(&mut producer, unit)?;
        }
        if is_sample {
            producer.state.end_picture(producer.graph);
        }
        Ok(producer.completed_key)
    }
}

pub(crate) struct RecordProducer<'a> {
    state: &'a mut TrackState,
    graph: &'a mut PresentationIndex,
    sequences: &'a mut HashMap<ConfigurationId, Arc<Av1SequenceHeader>>,
    frame: &'a MediaFrame,
    metadata: Option<SampleDescription>,
    source: &'a ByteSource,
    completed_key: Option<FrameId>,
}

impl RecordProducer<'_> {
    fn push(&mut self, kind: ActionKind, units: Vec<SubUnitId>) -> DecodeActionId {
        self.graph.push(
            self.frame.id,
            self.frame.track_id,
            self.state.config,
            kind,
            units,
        )
    }

    fn damage(&mut self, units: Vec<SubUnitId>) {
        self.state.reset_references(self.graph);
        self.state.pending_configuration = false;
        self.graph.set_restart(self.frame.id, Restart::Damaged);
        self.push(
            ActionKind::Unresolved(MissingDependency::DamagedInput),
            units,
        );
    }

    fn configure(&mut self, cause: ConfigurationCause, units: Vec<SubUnitId>) -> ConfigurationId {
        let previous = self.state.config;
        let generation = match self.metadata {
            Some(m) if cause != ConfigurationCause::SequenceHeader => m.generation,
            _ => previous
                .and_then(|id| self.graph.configuration(id))
                .map_or(0, |p| p.generation + 1),
        };
        let id = self.graph.configure(|id| Configuration {
            id,
            track: self.frame.track_id,
            record: self.frame.id,
            cause,
            description: self.metadata.map(|m| m.index),
            generation,
            previous: if cause == ConfigurationCause::InBand {
                previous
            } else {
                None
            },
            units: units.clone(),
        });
        self.state.config = Some(id);
        self.push(ActionKind::Configure(id), units);
        id
    }

    fn install(&mut self, id: ConfigurationId, sequence: Av1SequenceHeader) {
        let sequence = Arc::new(sequence);
        self.sequences.insert(id, sequence.clone());
        self.state.sequence = Some(sequence);
    }

    fn vp8(&mut self, unit: &SubUnit) -> AnalyzerResult<()> {
        let raw = self.source.slice_bytes(unit.byte_range.clone())?;
        match Vp8FrameHeader::inspect(&raw) {
            Ok(h) => {
                self.graph.reconstruct(
                    self.frame.id,
                    self.frame.track_id,
                    self.state.config,
                    unit.id,
                    None,
                    h.show_frame,
                );
            }
            Err(_) => self.damage(vec![unit.id]),
        }
        Ok(())
    }

    fn vp9(&mut self, unit: &SubUnit) -> AnalyzerResult<()> {
        let raw = self.source.slice_bytes(unit.byte_range.clone())?;
        let Ok(Vp9Frame { header }) = Vp9Frame::decode_exact(raw) else {
            self.damage(vec![unit.id]);
            return Ok(());
        };
        if let Vp9FrameHeaderKind::ShowExistingFrame {
            frame_to_show_map_idx,
        } = header.kind
        {
            self.existing(unit.id, frame_to_show_map_idx, None);
            return Ok(());
        }
        let picture = self.graph.reconstruct(
            self.frame.id,
            self.frame.track_id,
            self.state.config,
            unit.id,
            None,
            header.shown(),
        );
        self.state.refresh(
            header.refresh_frame_flags(),
            Reference {
                picture: picture.id,
                showable: true,
                key: false,
                frame_id: None,
                order_hint: None,
            },
        );
        Ok(())
    }

    fn existing(&mut self, unit: SubUnitId, slot: u8, display_id: Option<u16>) {
        let action = self.push(ActionKind::ShowExisting { slot }, vec![unit]);
        let current = self.state.slots[slot as usize].as_ref();
        let target = match current.map(|s| s.reference) {
            None => Err(MissingDependency::EmptySlot(slot)),
            Some(reference) if !reference.showable => Err(MissingDependency::NotShowable(slot)),
            Some(reference) if display_id.is_some() && display_id != reference.frame_id => {
                Err(MissingDependency::FrameIdMismatch(slot))
            }
            Some(mut reference) => {
                if reference.key {
                    reference.showable = false;
                    let mut syntax = current.and_then(|s| s.header.clone());
                    if let Some(header) = &mut syntax {
                        Arc::make_mut(header).showable_frame = false;
                    }
                    self.state.refresh_with_header(0xff, reference, syntax);
                }
                Ok(reference.picture)
            }
        };
        self.graph.present(action, target);
    }

    fn av1(&mut self, unit: &SubUnit) -> AnalyzerResult<()> {
        let raw = self.source.slice_bytes(unit.byte_range.clone())?;
        let Ok(obu) = Av1Obu::decode_exact(raw) else {
            self.damage(vec![unit.id]);
            return Ok(());
        };
        match obu.header.obu_type {
            Av1ObuType::SequenceHeader => {
                self.state.end_picture(self.graph);
                match Av1SequenceHeader::from_obu(&obu) {
                    Ok(sequence) if self.state.sequence.as_deref() != Some(&sequence) => {
                        self.state.reset_references(self.graph);
                        let id = self.configure(ConfigurationCause::SequenceHeader, vec![unit.id]);
                        self.install(id, sequence);
                    }
                    Ok(_) => {}
                    Err(_) => self.damage(vec![unit.id]),
                }
            }
            Av1ObuType::TemporalDelimiter => self.state.end_picture(self.graph),
            Av1ObuType::TileGroup | Av1ObuType::RedundantFrameHeader => {
                self.av1_continuation(obu, unit.id);
            }
            Av1ObuType::FrameHeader | Av1ObuType::Frame => self.av1_frame(&obu, unit.id),
            _ => {}
        }
        Ok(())
    }

    fn av1_continuation(&mut self, obu: Av1Obu, unit: SubUnitId) {
        let Some(open) = self.state.open.as_mut() else {
            self.state.reset_references(self.graph);
            self.push(
                ActionKind::Unresolved(MissingDependency::MissingHeader),
                vec![unit],
            );
            self.graph.set_restart(self.frame.id, Restart::Damaged);
            return;
        };
        if obu.payload.is_empty() || Self::layer(&obu) != open.layer {
            self.damage(vec![unit]);
            return;
        }
        if obu.header.obu_type == Av1ObuType::RedundantFrameHeader {
            if validate_header_copy(&open.original, &obu.payload).is_err() {
                self.damage(vec![unit]);
            } else {
                self.graph.extend(open.action, unit);
            }
            return;
        }
        if let Some((picture, _)) = &open.pending
            && let Some(header) = &picture.header
        {
            let Ok(next) = group_end(header, obu.payload, open.next_tile, false) else {
                self.damage(vec![unit]);
                return;
            };
            open.next_tile = next;
            if next < header.tile_info.count() {
                self.graph.extend(open.action, unit);
                return;
            }
        }
        let (action, layer) = (open.action, open.layer);
        self.graph.extend(action, unit);
        if let Some((picture, restart)) = open.pending.take() {
            if picture.header.is_some() {
                // Any further group needs a new header of its own.
                self.state.open = None;
            }
            let record = self.graph.action(action).expect("open header").record;
            self.graph.set_restart(record, restart);
            if record != self.frame.id && restart == Restart::Candidate {
                self.completed_key = Some(record);
            }
            self.complete_av1(action, picture, layer);
        }
    }

    fn layer(obu: &Av1Obu) -> Option<PictureLayer> {
        obu.header.extension.map(|e| PictureLayer {
            temporal: e.temporal_id.get(),
            spatial: e.spatial_id.get(),
        })
    }

    fn av1_frame(&mut self, obu: &Av1Obu, unit: SubUnitId) {
        self.state.end_picture(self.graph);
        let Some(sequence) = self.state.sequence.as_deref() else {
            self.graph
                .set_restart(self.frame.id, Restart::MissingConfiguration);
            self.push(
                ActionKind::Unresolved(MissingDependency::Configuration),
                vec![unit],
            );
            return;
        };
        let ctx = HeaderContext {
            sequence,
            obu_type: obu.header.obu_type,
            extension: obu.header.extension,
            references: self
                .state
                .slots
                .each_ref()
                .map(|slot| slot.as_ref().and_then(|s| s.header.as_deref())),
        };
        let picture = match FrameSyntax::decode_with_prefix(obu.payload.clone(), ctx) {
            Ok((
                FrameSyntax::ShowExisting {
                    slot,
                    display_frame_id,
                },
                _,
            )) => {
                return self.existing(unit, slot, display_frame_id);
            }
            Ok((FrameSyntax::Coded(header), tiles)) => {
                if obu.header.obu_type == Av1ObuType::Frame
                    && group_end(&header, tiles, 0, true).is_err()
                {
                    return self.damage(vec![unit]);
                }
                CodedPicture {
                    show: header.show_frame,
                    refresh: header.refresh_frame_flags,
                    invalidate: header.invalidated_slots,
                    showable: header.showable_frame,
                    key: header.kind == Av1FrameType::Key,
                    frame_id: header.current_frame_id,
                    order_hint: (sequence.tools.order_hint_bits != 0).then_some(header.order_hint),
                    header: Some(Arc::from(header)),
                }
            }
            Err(error) => {
                // A valid display instruction can diagnose an unavailable
                // slot even if decoding it would fail. A partial record may
                // likewise describe timing without establishing tile geometry.
                let Ok(prefix) = Av1FrameHeaderPrefix::from_obu(obu, sequence) else {
                    return self.damage(vec![unit]);
                };
                match prefix.action {
                    Av1FrameAction::ShowExisting {
                        slot,
                        display_frame_id,
                    } => {
                        return self.existing(unit, slot, display_frame_id);
                    }
                    Av1FrameAction::Coded {
                        kind,
                        show_frame,
                        showable_frame,
                        current_frame_id,
                        order_hint,
                        refresh_frame_flags,
                        ref_order_hints,
                        ..
                    } if matches!(
                        error,
                        Av1CodecError::Wire(WireCodecError::UnexpectedEof { .. })
                            | Av1CodecError::MissingReference { .. }
                    ) =>
                    {
                        CodedPicture {
                            show: show_frame,
                            refresh: refresh_frame_flags,
                            invalidate: self.state.prefix_invalidations(
                                sequence,
                                current_frame_id,
                                ref_order_hints,
                            ),
                            showable: showable_frame,
                            key: kind == Av1FrameType::Key,
                            frame_id: current_frame_id,
                            order_hint,
                            header: None,
                        }
                    }
                    _ => return self.damage(vec![unit]),
                }
            }
        };
        let original = if obu.header.obu_type == Av1ObuType::FrameHeader {
            // Keep the clock on the sample, but do not navigate to an
            // incomplete picture. A completed show action sets it to true.
            self.graph.no_display(self.frame.id);
            let Ok(content) = frame_header_content(&obu.payload) else {
                return self.damage(vec![unit]);
            };
            Some(obu.payload.slice(..content.len()))
        } else {
            None
        };
        let action = self.push(
            ActionKind::Unresolved(MissingDependency::MissingPayload),
            vec![unit],
        );
        let layer = Self::layer(obu);
        if let Some(original) = original {
            let restart = self.graph.restart(self.frame.id);
            self.graph.set_restart(self.frame.id, Restart::Unknown);
            self.state.open = Some(OpenPicture {
                action,
                layer,
                original,
                next_tile: 0,
                pending: Some((picture, restart)),
            });
        } else {
            self.complete_av1(action, picture, layer);
        }
    }

    fn complete_av1(
        &mut self,
        action: DecodeActionId,
        picture: CodedPicture,
        layer: Option<PictureLayer>,
    ) {
        for (i, slot) in self.state.slots.iter_mut().enumerate() {
            if picture.invalidate & (1 << i) != 0 {
                *slot = None;
            }
        }
        let id = self.graph.complete(action, layer, picture.show).id;
        self.state.refresh_with_header(
            picture.refresh,
            Reference {
                picture: id,
                showable: picture.showable,
                key: picture.key,
                frame_id: picture.frame_id,
                order_hint: picture.order_hint,
            },
            picture.header,
        );
    }
}

pub(crate) fn configuration_only(_: &mut RecordProducer<'_>, _: &SubUnit) -> AnalyzerResult<()> {
    Ok(())
}
pub(crate) fn vp8(p: &mut RecordProducer<'_>, u: &SubUnit) -> AnalyzerResult<()> {
    if u.kind == crate::units::VP8_FRAME {
        p.vp8(u)?;
    }
    Ok(())
}
pub(crate) fn vp9(p: &mut RecordProducer<'_>, u: &SubUnit) -> AnalyzerResult<()> {
    if u.kind == crate::units::VP9_FRAME {
        p.vp9(u)?;
    }
    Ok(())
}
pub(crate) fn av1(p: &mut RecordProducer<'_>, u: &SubUnit) -> AnalyzerResult<()> {
    if matches!(
        u.kind,
        SubUnitKind::Tagged {
            schema: crate::units::AV1_OBU,
            ..
        }
    ) {
        p.av1(u)?;
    }
    Ok(())
}
