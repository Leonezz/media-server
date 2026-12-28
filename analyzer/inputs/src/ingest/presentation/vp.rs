//! VP8 has no numbered display slots. VP9 slots identify reconstructed
//! pictures, including hidden pictures and siblings within one superframe.
use super::*;
use crate::{SubUnit, presentation::PictureId, video::Vp9PictureFormat};
use codec_vp8::frame::Vp8FrameHeader;
use codec_vp9::header::{
    Vp9ColorConfig, Vp9Frame, Vp9FrameHeader, Vp9FrameHeaderKind, Vp9Restart, Vp9SizeSource,
    valid_reference_scale,
};
use wire_codec::WireDecode;

#[derive(Debug, Clone, Default)]
pub(crate) struct Vp8;

impl Algorithm for Vp8 {
    const VIEWS: &'static [ViewDescriptor] = &[ViewDescriptor {
        key: Key::literal("vp8-visibility"),
        title: "Frame visibility",
        kind: ViewKind::Presentation,
    }];
    fn process(p: &mut RecordProducer<'_, Self>, record: RecordContext<'_>) -> AnalyzerResult<()> {
        for unit in record
            .children()
            .filter(|u| u.kind == crate::units::VP8_FRAME)
        {
            let raw = record.source.slice_bytes(unit.byte_range.clone())?;
            match Vp8FrameHeader::inspect(&raw) {
                Ok(h) => {
                    p.graph.reconstruct(
                        p.frame.id,
                        p.frame.track_id,
                        *p.config,
                        unit.id,
                        None,
                        h.show_frame,
                    );
                }
                Err(_) => p.damage(vec![unit.id]),
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Vp9 {
    // A stream can start without a vpcC. Once a sequence header is
    // declared, a rejected replacement cannot become an implicit default.
    requires_vpcc: bool,
    started: bool,
    slots: [Option<PictureId>; 8],
    active_color: Option<Vp9ColorConfig>,
    // Store changes only. An unresolved size after a reset must also
    // terminate the previous interval. Old pictures remain navigable.
    formats: imbl::OrdMap<PictureId, Vp9PictureFormat>,
}

impl Vp9 {
    fn format(&self, picture: PictureId) -> Option<Vp9PictureFormat> {
        self.formats.get_prev(&picture).map(|(_, format)| *format)
    }

    // Missing input is inconclusive. A known format contradiction,
    // however, cannot establish colour or supply inherited dimensions.
    fn incompatible_reference(&self, header: &Vp9FrameHeader) -> bool {
        let Some(prediction) = header.prediction() else {
            return false;
        };
        if self
            .active_color
            .is_some_and(|c| c.validate_for(header.profile).is_err())
        {
            return true;
        }
        let references = prediction
            .references
            .map(|r| self.slots[usize::from(r.slot())].and_then(|id| self.format(id)));
        if references.iter().flatten().any(|previous| {
            previous.profile != header.profile
                || self
                    .active_color
                    .zip(previous.color)
                    .is_some_and(|(active, old)| !active.reference_compatible(old))
        }) {
            return true;
        }
        // An inherited size already fits its supplying reference. With
        // explicit dimensions, only three known failures prove a conflict.
        let Vp9SizeSource::Explicit(coded) = prediction.size else {
            return false;
        };
        let current = coded.map(|n| n.get() as usize);
        references.into_iter().all(|r| {
            r.and_then(|p| p.size).is_some_and(|size| {
                !valid_reference_scale(size.coded.map(|n| n.get() as usize), current)
            })
        })
    }
}

impl Producers<Vp9> {
    pub(crate) fn format(&self, track: TrackId, picture: PictureId) -> Option<Vp9PictureFormat> {
        self.tracks.get(&track)?.algorithm.format(picture)
    }
}

impl Algorithm for Vp9 {
    const VIEWS: &'static [ViewDescriptor] = &[ViewDescriptor {
        key: Key::literal("vp9-superframe"),
        title: "Superframe and display order",
        kind: ViewKind::Presentation,
    }];
    fn discard_configuration(&mut self) {
        self.requires_vpcc = true;
    }
    fn reset(&mut self, _: &mut PresentationIndex) {
        self.started = false;
        self.active_color = None;
        self.slots.fill(None);
    }
    fn process(p: &mut RecordProducer<'_, Self>, record: RecordContext<'_>) -> AnalyzerResult<()> {
        for (index, unit) in record
            .children()
            .filter(|u| u.kind == crate::units::VP9_FRAME)
            .enumerate()
        {
            p.vp9(unit, index == 0)?;
        }
        Ok(())
    }
}
impl RecordProducer<'_, Vp9> {
    fn vp9(&mut self, unit: &SubUnit, first: bool) -> AnalyzerResult<()> {
        let raw = self.source.slice_bytes(unit.byte_range.clone())?;
        let Ok(Vp9Frame { header, restart }) = Vp9Frame::decode_exact(raw) else {
            self.damage(vec![unit.id]);
            return Ok(());
        };
        if self.state.requires_vpcc && self.config.is_none() {
            self.graph
                .set_restart(self.frame.id, Restart::MissingConfiguration);
            let reason = MissingDependency::Configuration;
            let action = self.push(ActionKind::Unresolved(reason), vec![unit.id]);
            if header.shown() {
                self.graph.present(action, Err(reason));
            } else {
                self.graph.no_display(self.frame.id);
            }
            return Ok(());
        }
        // Replay starts at record boundaries. Keep an earlier anchor when
        // a partial refresh may still depend on its slots or contexts.
        if first
            && (restart == Vp9Restart::Independent
                || restart == Vp9Restart::SequenceStart && !self.state.started)
        {
            self.graph.set_restart(self.frame.id, Restart::Candidate);
            self.state.started = true;
            self.state.slots.fill(None);
        }
        if let Vp9FrameHeaderKind::ShowExistingFrame {
            frame_to_show_map_idx,
        } = header.kind
        {
            let slot = frame_to_show_map_idx;
            let action = self.push(ActionKind::ShowExisting { slot }, vec![unit.id]);
            let target = self.state.slots[usize::from(slot)]
                .ok_or(MissingDependency::EmptySlot(slot))
                .and_then(|id| {
                    self.state
                        .format(id)
                        .filter(|p| p.profile == header.profile)
                        .map(|_| id)
                        .ok_or(MissingDependency::Vp9ProfileMismatch(slot))
                });
            self.graph.present(action, target);
            return Ok(());
        }
        let picture = self.graph.reconstruct(
            self.frame.id,
            self.frame.track_id,
            *self.config,
            unit.id,
            None,
            header.shown(),
        );

        // Preserve the coded action and display clock so the native
        // decoder can still report the original VP9 reference error.
        // Never inherit or publish slots across a known contradiction.
        let incompatible = self.state.incompatible_reference(&header);
        if incompatible {
            self.state.reset(self.graph);
        } else if let Some(intra) = header.intra_info() {
            self.state.active_color = Some(intra.color_config);
        }
        // Inter colour follows the last coded picture. Dimensions can
        // select any one of the three bindings, including a slot about
        // to be replaced by this very picture.
        let size = header.picture_size(|slot| {
            let id = self.state.slots[usize::from(slot)]?;
            self.state.format(id)?.size
        });
        let format = Vp9PictureFormat {
            profile: header.profile,
            color: self.state.active_color,
            size,
        };
        if self
            .state
            .formats
            .get_max()
            .is_none_or(|(_, last)| last != &format)
        {
            self.state.formats.insert(picture.id, format);
        }
        if incompatible {
            return Ok(());
        }
        for (i, slot) in self.state.slots.iter_mut().enumerate() {
            if header.refresh_frame_flags() & (1 << i) != 0 {
                *slot = Some(picture.id);
            }
        }
        Ok(())
    }
}
