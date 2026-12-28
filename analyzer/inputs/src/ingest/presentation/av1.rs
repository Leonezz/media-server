//! Sequence headers, open tile groups and reference validity are private to AV1.
use std::sync::Arc;

use super::*;
use crate::{
    SubUnit, SubUnitKind,
    ingest::av1::PictureSize,
    presentation::{PictureId, PictureLayer},
};
use codec_av1::{
    av1c::Av1CodecConfigurationRecord,
    errors::{Av1CodecError, Av1CodecResult},
    frame::{Av1FrameAction, Av1FrameHeaderPrefix, Av1FrameType},
    headers::{
        FrameHeader, FrameSyntax, HeaderContext, frame_header_content, frame_id_expired,
        read_tile_group, validate_header_copy,
    },
    obu::{Av1Obu, Av1ObuType},
    seq::{Av1OperatingPointIdc, Av1OperatingPointIndex, Av1SequenceHeader},
};
use tokio_util::bytes::Bytes;
use wire_codec::{ByteReader, WireCodecError, WireDecode, WireDecodeWith};
use yams_diagnostics::{Diagnostic, ResultExt, frame};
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

#[derive(Debug, Clone)]
struct ActiveSequence {
    header: Arc<Av1SequenceHeader>,
    layers: Av1OperatingPointIdc,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Av1 {
    operating_point: Option<Av1OperatingPointIndex>,
    sequences: HashMap<ConfigurationId, Arc<Av1SequenceHeader>>,
    // Store changes only. A header-less picture ends the preceding run.
    sizes: imbl::OrdMap<PictureId, Option<PictureSize>>,
    sequence: Option<ActiveSequence>,
    slots: [Option<Slot>; 8],
    previous_frame_id: Option<u16>,
    open: Option<OpenPicture>,
}

impl Av1 {
    fn end_picture(&mut self, graph: &mut PresentationIndex) {
        if let Some(open) = self.open.take()
            && open.pending.is_some()
        {
            // Only a sample, picture or stream boundary makes a missing
            // payload definitive. The header may be in an earlier record.
            let record = graph.action(open.action).expect("open header").record;
            graph.set_restart(record, Restart::Damaged);
            self.slots.fill(None);
            self.previous_frame_id = None;
        }
    }

    fn reset_references(&mut self, graph: &mut PresentationIndex) {
        self.end_picture(graph);
        self.slots.fill(None);
        self.previous_frame_id = None;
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

impl Producers<Av1> {
    pub(crate) fn picture_size(&self, track: TrackId, id: PictureId) -> Option<PictureSize> {
        self.tracks
            .get(&track)?
            .algorithm
            .sizes
            .get_prev(&id)
            .and_then(|(_, size)| *size)
    }

    pub(crate) fn new(selection: Option<(TrackId, Av1OperatingPointIndex)>) -> Self {
        let mut result = Self::default();
        if let Some((track, index)) = selection {
            result
                .tracks
                .entry(track)
                .or_default()
                .algorithm
                .operating_point = Some(index);
        }
        result
    }

    pub(crate) fn selected_operating_point(
        &self,
        track: TrackId,
    ) -> Option<Av1OperatingPointIndex> {
        let state = &self.tracks.get(&track)?.algorithm;
        if state.sequences.is_empty() {
            return None;
        }
        state.operating_point
    }

    pub(crate) fn sequence(
        &self,
        track: TrackId,
        id: ConfigurationId,
    ) -> Option<&Av1SequenceHeader> {
        self.tracks
            .get(&track)?
            .algorithm
            .sequences
            .get(&id)
            .map(AsRef::as_ref)
    }
}

impl Algorithm for Av1 {
    const VIEWS: &'static [ViewDescriptor] = &[ViewDescriptor {
        key: Key::literal("av1-pictures"),
        title: "Picture assembly and redisplay",
        kind: ViewKind::Presentation,
    }];

    fn end(&mut self, graph: &mut PresentationIndex) {
        self.end_picture(graph);
    }
    fn reset(&mut self, graph: &mut PresentationIndex) {
        self.reset_references(graph);
    }
    fn discard_configuration(&mut self) {
        self.sequence = None;
    }
    fn invalidates_configuration() -> bool {
        true
    }

    fn pending_start(&self, graph: &PresentationIndex) -> Option<usize> {
        let open = self.open.as_ref()?;
        open.pending.as_ref()?;
        Some(graph.action(open.action).expect("open header").record.0 as usize)
    }
    fn prefix_unchanged(&self, before: &PresentationIndex, after: &PresentationIndex) -> bool {
        // A group may extend a previously published action without creating a picture.
        self.open.as_ref().is_none_or(|open| {
            let old = before.action(open.action).expect("open header");
            after.action(open.action).is_some_and(|new| {
                new.units.len() == old.units.len()
                    && new.kind == old.kind
                    && after.restart(old.record) == before.restart(old.record)
            })
        })
    }

    fn inline_configuration(record: RecordContext<'_>) -> bool {
        // Elementary sequence OBUs share the same in-band grammar as an
        // access unit. A config OBU nested inside av1C belongs to the record.
        !record
            .children()
            .any(|u| u.kind == crate::units::AV1_DECODER_CONFIG)
            && record.children().any(is_obu)
    }
    fn configuration(
        p: &mut RecordProducer<'_, Self>,
        id: ConfigurationId,
        record: RecordContext<'_>,
    ) -> AnalyzerResult<()> {
        let units = || record.children();
        let source = record.source;
        if let Some(unit) = units().find(|unit| unit.kind == crate::units::AV1_SEQUENCE_HEADER) {
            let raw = source.slice_bytes(unit.byte_range.clone())?;
            if let Ok(sequence) = Av1SequenceHeader::parse_payload(&raw) {
                p.install(id, sequence)?;
            }
        } else if let Some(unit) =
            units().find(|unit| unit.kind == crate::units::AV1_DECODER_CONFIG)
        {
            let raw = source.slice_bytes(unit.byte_range.clone())?;
            if let Ok(Some(sequence)) = Av1CodecConfigurationRecord::decode_exact(raw)
                .and_then(|record| record.parse_sequence_header())
            {
                p.install(id, sequence)?;
            }
        }

        Ok(())
    }
    fn process(p: &mut RecordProducer<'_, Self>, record: RecordContext<'_>) -> AnalyzerResult<()> {
        if record.frame.kind == FrameKind::Unit || p.state.operating_point.is_some() {
            p.graph.no_display(record.frame.id);
        }
        // A container sync flag may describe an excluded layer. Only the
        // first retained picture can establish a restart for this record.
        if p.state.operating_point.is_some()
            && matches!(
                p.graph.restart(record.frame.id),
                Restart::Candidate | Restart::Dependent
            )
        {
            p.graph.set_restart(record.frame.id, Restart::Filtered);
        }
        for unit in record.children().filter(|u| is_obu(u)) {
            p.av1(unit)?;
        }
        Ok(())
    }
}

fn is_obu(u: &SubUnit) -> bool {
    matches!(
        u.kind,
        SubUnitKind::Tagged {
            schema: crate::units::AV1_OBU,
            ..
        }
    )
}

impl RecordProducer<'_, Av1> {
    fn install(&mut self, id: ConfigurationId, sequence: Av1SequenceHeader) -> AnalyzerResult<()> {
        let layers = match self.state.operating_point {
            Some(index) => {
                sequence
                    .select_operating_point(index)
                    .ctx(crate::AnalyzerError::VideoSelection, |error| {
                        frame!(
                            "av1.select_operating_point",
                            track = self.frame.track_id.0,
                            record = self.frame.id.0
                        )
                        .with_reason(error.diagnostic())
                    })?
                    .idc
            }
            None => Av1OperatingPointIdc::ALL,
        };
        let header = Arc::new(sequence);
        self.state.sequences.insert(id, header.clone());
        self.state.sequence = Some(ActiveSequence { header, layers });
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
                    self.state.previous_frame_id = reference.frame_id;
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
        // AV1 §5.3.1 drops excluded OBUs before they can close an open
        // frame, consume a reference, or refresh decoder state. Physical
        // sub-units are still available through the recording index.
        if self
            .state
            .sequence
            .as_ref()
            .is_some_and(|s| !s.layers.includes_obu(&obu.header))
        {
            return Ok(());
        }
        match obu.header.obu_type {
            Av1ObuType::SequenceHeader => {
                self.state.end_picture(self.graph);
                match Av1SequenceHeader::from_obu(&obu) {
                    Ok(sequence)
                        if self.state.sequence.as_ref().map(|s| s.header.as_ref())
                            != Some(&sequence) =>
                    {
                        self.state.reset_references(self.graph);
                        let id = self.configure(ConfigurationCause::SequenceHeader, vec![unit.id]);
                        self.install(id, sequence)?;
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
        if self.graph.restart(self.frame.id) == Restart::Filtered {
            self.graph.set_restart(self.frame.id, Restart::Dependent);
        }
        let Some(sequence) = self.state.sequence.as_ref().map(|s| s.header.as_ref()) else {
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
            previous_frame_id: self.state.previous_frame_id,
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
        if self.state.operating_point.is_some()
            && picture.key
            && picture.show
            && self
                .graph
                .actions_for_record(self.frame.id)
                .all(|a| matches!(a.kind, ActionKind::Configure(_)))
        {
            self.graph.set_restart(self.frame.id, Restart::Candidate);
        }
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
        // Frame IDs advance independently of the slot refresh mask. An
        // incomplete tile group must not become the previous picture.
        self.state.previous_frame_id = picture.frame_id;
        let id = self.graph.complete(action, layer, picture.show).id;
        let size = picture.header.as_ref().map(|h| PictureSize {
            decoded: [h.upscaled_width, h.height],
            render: [h.render_width, h.render_height],
        });
        let sizes = &mut self.state.sizes;
        if sizes.get_max().and_then(|(_, previous)| *previous) != size {
            sizes.insert(id, size);
        }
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
