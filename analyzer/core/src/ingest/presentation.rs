//! Map verified syntax and container evidence to the shared identities.
//! Each track owns its own sequence, open action and reference history.
use std::sync::Arc;

use codec_av1::{
    av1c::Av1CodecConfigurationRecord,
    frame::{Av1FrameAction, Av1FrameHeaderPrefix, Av1FrameType},
    obu::{Av1Obu, Av1ObuType},
    seq::Av1SequenceHeader,
};
use codec_vp8::frame::Vp8FrameHeader;
use codec_vp9::header::{Vp9FrameHeader, Vp9FrameHeaderKind};
use imbl::HashMap;
use media_core::sample::SamplePayload;
use wire_codec::WireDecode;

use super::{IngestDraft, mp4::Mp4Record};
use crate::{
    AnalyzerResult, ByteSource, CodecKind, FrameId, FrameKind, InputFormat, MediaFrame, SubUnit,
    SubUnitId, SubUnitKind, TrackId,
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

#[derive(Debug, Clone, Copy)]
struct OpenPicture {
    action: DecodeActionId,
    layer: Option<PictureLayer>,
    // An independent frame header declares an action. The first tile
    // group establishes its picture. Further groups extend the same action.
    pending: Option<(Av1FrameAction, Restart)>,
}

#[derive(Debug, Clone, Default)]
struct TrackState {
    epoch: Option<u64>,
    config: Option<ConfigurationId>,
    sequence: Option<Arc<Av1SequenceHeader>>,
    slots: [Option<Reference>; 8],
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
        for (index, slot) in self.slots.iter_mut().enumerate() {
            if flags & (1 << index) != 0 {
                *slot = Some(reference);
            }
        }
    }

    fn invalidate_ids(&mut self, current: u16, seq: &Av1SequenceHeader) {
        let Some(lengths) = seq.tools.frame_id_lengths else {
            return;
        };
        let modulus = 1u32 << (lengths.delta + lengths.additional);
        let window = 1u32 << lengths.delta;
        for slot in &mut self.slots {
            if let Some(id) = slot.and_then(|r| r.frame_id)
                && (modulus + u32::from(current) - u32::from(id)) % modulus > window
            {
                *slot = None;
            }
        }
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
                let open = state.open?;
                open.pending?;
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
        self.tracks.values().filter_map(|s| s.open).all(|open| {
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
        format: InputFormat,
        source: &ByteSource,
        draft: &IngestDraft,
        frame: &MediaFrame,
    ) -> AnalyzerResult<Option<FrameId>> {
        let mp4 = draft.container_configs.mp4.frames.get(&frame.id);
        let epoch = mp4.and_then(|m| m.discontinuity_sequence);
        let state = self.tracks.entry(frame.track_id).or_default();
        if state.epoch.is_some() && state.epoch != epoch {
            state.reset_references(graph);
        }
        state.epoch = epoch;
        let restart = match frame.kind {
            _ if frame.is_corrupted => Restart::Damaged,
            FrameKind::VideoKey => Restart::Candidate,
            FrameKind::VideoDelta => Restart::Dependent,
            _ => Restart::Unknown,
        };
        graph.begin(frame.id, restart);
        let is_sample = match format {
            InputFormat::Mp4 => mp4.is_some_and(|m| m.clock().is_some()),
            InputFormat::Ivf => true,
            InputFormat::Flv | InputFormat::AacAdts => matches!(
                frame.kind,
                FrameKind::Audio | FrameKind::VideoKey | FrameKind::VideoDelta | FrameKind::Unit
            ),
            _ => false,
        };
        let description = mp4.map(|m| m.source.description_index);
        if is_sample {
            let active = if mp4.is_some_and(|m| m.config.is_none()) {
                None
            } else {
                state.config
            };
            graph.add_sample(frame.id, frame.track_id, epoch, description, active);
        }
        let mut producer = RecordProducer {
            state,
            graph,
            sequences: &mut self.sequences,
            frame,
            mp4,
            source,
            completed_key: None,
        };
        let units = || {
            frame
                .sub_units
                .iter()
                .filter_map(|id| draft.sub_units.get(id.0 as usize))
        };
        if frame.is_corrupted {
            producer.damage(frame.sub_units.clone());
            if frame.kind == FrameKind::Config || frame.codec == CodecKind::Av1 {
                producer.state.sequence = None;
                producer.state.config = None;
            }
            return Ok(None);
        }
        if frame.kind == FrameKind::Config && format != InputFormat::Av1Obu {
            if mp4.is_some_and(|r| matches!(r.source.payload, SamplePayload::InBand)) {
                // Derived records have no byte range. Bind the actual parameter
                // units when the following sample arrives.
                producer.state.pending_configuration = true;
                return Ok(None);
            }
            producer.state.reset_references(producer.graph);
            producer.state.sequence = None;
            let cause = if mp4.is_some() {
                ConfigurationCause::Description
            } else {
                ConfigurationCause::SequenceHeader
            };
            // A mounted sequence or parameter set describes bytes already
            // owned by its configuration record. Never count them twice.
            let origins = match units().find(|u| {
                matches!(
                    u.kind,
                    SubUnitKind::AvcDecoderConfig
                        | SubUnitKind::HevcDecoderConfig
                        | SubUnitKind::Av1DecoderConfig
                )
            }) {
                Some(outer) => vec![outer.id],
                None => units()
                    .filter(|u| {
                        !matches!(u.kind, SubUnitKind::Av1SequenceHeader | SubUnitKind::FlvTag)
                    })
                    .map(|u| u.id)
                    .collect(),
            };
            let id = producer.configure(cause, origins);
            if frame.codec == CodecKind::Av1 {
                if let Some(unit) = units().find(|unit| unit.kind == SubUnitKind::Av1SequenceHeader)
                {
                    let raw = source.slice_bytes(unit.byte_range.clone())?;
                    if let Ok(sequence) = Av1SequenceHeader::parse_payload(&raw) {
                        producer.install(id, sequence);
                    }
                } else if let Some(unit) =
                    units().find(|unit| unit.kind == SubUnitKind::Av1DecoderConfig)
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
            if mp4.is_some_and(|m| m.status != super::mp4::Mp4DescriptionStatus::Supported) {
                producer.state.reset_references(producer.graph);
                return Ok(None);
            }
            if frame.codec == CodecKind::Av1 {
                producer.graph.no_display(frame.id);
            }
        }
        for unit in units() {
            match unit.kind {
                SubUnitKind::Vp8Frame => producer.vp8(unit)?,
                SubUnitKind::Vp9Frame => producer.vp9(unit)?,
                SubUnitKind::Av1Obu { .. } => producer.av1(unit)?,
                _ => {}
            }
        }
        if is_sample {
            producer.state.end_picture(producer.graph);
        }
        Ok(producer.completed_key)
    }
}

struct RecordProducer<'a> {
    state: &'a mut TrackState,
    graph: &'a mut PresentationIndex,
    sequences: &'a mut HashMap<ConfigurationId, Arc<Av1SequenceHeader>>,
    frame: &'a MediaFrame,
    mp4: Option<&'a Mp4Record>,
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
        let generation = match self.mp4 {
            Some(m) if cause != ConfigurationCause::SequenceHeader => m.source.generation,
            _ => previous
                .and_then(|id| self.graph.configuration(id))
                .map_or(0, |p| p.generation + 1),
        };
        let id = self.graph.configure(|id| Configuration {
            id,
            track: self.frame.track_id,
            record: self.frame.id,
            cause,
            description: self.mp4.map(|m| m.source.description_index),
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
        let Ok(header) = Vp9FrameHeader::inspect(&raw) else {
            self.damage(vec![unit.id]);
            return Ok(());
        };
        let (show, flags) = match header.kind {
            Vp9FrameHeaderKind::ShowExistingFrame {
                frame_to_show_map_idx,
            } => {
                self.existing(unit.id, frame_to_show_map_idx, None);
                return Ok(());
            }
            Vp9FrameHeaderKind::KeyFrame { show_frame, .. } => (show_frame, 0xff),
            Vp9FrameHeaderKind::IntraOnly {
                refresh_frame_flags,
                ..
            } => (false, refresh_frame_flags),
            Vp9FrameHeaderKind::InterFrame {
                show_frame,
                refresh_frame_flags,
                ..
            } => (show_frame, refresh_frame_flags),
        };
        let picture = self.graph.reconstruct(
            self.frame.id,
            self.frame.track_id,
            self.state.config,
            unit.id,
            None,
            show,
        );
        self.state.refresh(
            flags,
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
        let target = match self.state.slots[slot as usize] {
            None => Err(MissingDependency::EmptySlot(slot)),
            Some(reference) if !reference.showable => Err(MissingDependency::NotShowable(slot)),
            Some(reference) if display_id.is_some() && display_id != reference.frame_id => {
                Err(MissingDependency::FrameIdMismatch(slot))
            }
            Some(reference) => {
                if reference.key {
                    self.state.refresh(
                        0xff,
                        Reference {
                            showable: false,
                            ..reference
                        },
                    );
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
                let Some(mut open) = self.state.open else {
                    self.push(
                        ActionKind::Unresolved(MissingDependency::MissingHeader),
                        vec![unit.id],
                    );
                    self.graph.set_restart(self.frame.id, Restart::Damaged);
                    return Ok(());
                };
                if obu.payload.is_empty() || Self::layer(&obu) != open.layer {
                    self.damage(vec![unit.id]);
                    return Ok(());
                }
                self.graph.extend(open.action, unit.id);
                if obu.header.obu_type == Av1ObuType::TileGroup
                    && let Some((header, restart)) = open.pending.take()
                {
                    let record = self.graph.action(open.action).expect("open header").record;
                    self.graph.set_restart(record, restart);
                    if record != self.frame.id && restart == Restart::Candidate {
                        self.completed_key = Some(record);
                    }
                    self.complete_av1(open.action, header, open.layer);
                    self.state.open = Some(open);
                }
            }
            Av1ObuType::FrameHeader | Av1ObuType::Frame => self.av1_frame(&obu, unit.id),
            _ => {}
        }
        Ok(())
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
        let Ok(prefix) = Av1FrameHeaderPrefix::from_obu(obu, sequence) else {
            self.damage(vec![unit]);
            return;
        };
        match prefix.action {
            Av1FrameAction::ShowExisting {
                slot,
                display_frame_id,
            } => self.existing(unit, slot, display_frame_id),
            header @ Av1FrameAction::Coded { show_frame, .. } => {
                let action = self.push(
                    ActionKind::Unresolved(MissingDependency::MissingPayload),
                    vec![unit],
                );
                let layer = Self::layer(obu);
                if obu.header.obu_type == Av1ObuType::FrameHeader {
                    if !show_frame {
                        self.graph.no_display(self.frame.id);
                    }
                    let restart = self.graph.restart(self.frame.id);
                    self.graph.set_restart(self.frame.id, Restart::Unknown);
                    self.state.open = Some(OpenPicture {
                        action,
                        layer,
                        pending: Some((header, restart)),
                    });
                } else {
                    self.complete_av1(action, header, layer);
                }
            }
        }
    }

    fn complete_av1(
        &mut self,
        action: DecodeActionId,
        header: Av1FrameAction,
        layer: Option<PictureLayer>,
    ) {
        let Av1FrameAction::Coded {
            kind,
            show_frame,
            showable_frame,
            current_frame_id,
            order_hint,
            refresh_frame_flags,
            ref_order_hints,
            ..
        } = header
        else {
            unreachable!("coded header")
        };
        if let Some(current) = current_frame_id {
            let sequence = self.state.sequence.clone().expect("validated sequence");
            self.state.invalidate_ids(current, &sequence);
        }
        if let Some(hints) = ref_order_hints {
            for (slot, hint) in self.state.slots.iter_mut().zip(hints) {
                if slot.is_some_and(|r| r.order_hint != Some(hint)) {
                    *slot = None;
                }
            }
        }
        let picture = self.graph.complete(action, layer, show_frame);
        self.state.refresh(
            refresh_frame_flags,
            Reference {
                picture: picture.id,
                showable: showable_frame,
                key: kind == Av1FrameType::Key,
                frame_id: current_frame_id,
                order_hint,
            },
        );
    }
}
