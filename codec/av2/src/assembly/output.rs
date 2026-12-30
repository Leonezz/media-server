//! AV2 §§5.18.2, 7.1, 7.3.2, 7.21 and 7.23. A committed instruction or
//! the explicit end of a complete bitstream can release implicit pictures.

use super::{
    Av2AssemblyError as Problem, Av2AssemblyPosition, Av2CodedFrame, Av2MetadataSource, Av2Output,
    Av2TemporalUnit, unit::random_access_kind,
};
use crate::{frame::leading, obu::Av2ObuType as Kind, seq::MAX_NUM_MLAYERS};
use std::collections::BTreeMap;

// Before the first MSDO an extended layer is keyed by X. Its eventual
// stream index can equal a different layer's old physical number (§7.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PresentationStream {
    Physical(u8),
    Assigned(u8),
}

/// §§6.16.11, 7.4.1 and E.5.7. The two most recent random access
/// points of one extended layer. The caller supplies native timestamps or
/// TU identities, establishes continuity and checks the actual display order.
#[derive(Debug, Clone, Copy)]
pub struct Av2PresentationAnchors<T> {
    latest: Option<(PresentationStream, T)>,
    previous: Option<T>,
}

impl<T> Default for Av2PresentationAnchors<T> {
    fn default() -> Self {
        Self {
            latest: None,
            previous: None,
        }
    }
}

impl<T: Copy> Av2PresentationAnchors<T> {
    /// Prepare the next anchors in decoding order, paired with this X's
    /// output instructions and their individual reference points. A missing
    /// reference is not time zero. The first actual display instead uses
    /// InitialPresentationDelay (§E.5.7). Retain the new anchors only after
    /// accepting the TU, even when no frame has temporal metadata.
    ///
    /// Pass the current physical X. On the first MSDO also advance any
    /// absent, previously anchored X to transfer its identity (no outputs).
    /// Other absent layers, discarded layers and mismatched streams return
    /// None. Start fresh after a discontinuity or a CMVS boundary.
    pub fn advance(
        self,
        unit: &Av2TemporalUnit,
        xlayer_id: u8,
        at: T,
    ) -> Option<(Self, impl Iterator<Item = (&Av2CodedFrame, Option<T>)>)> {
        use PresentationStream::{Assigned, Physical};

        let group = unit
            .extended_layers()
            .find(|g| g[0].header().xlayer_id() == xlayer_id);
        let assignment = unit.initial_stream_assignment();
        let stream = match group {
            Some([first, ..]) if !first.is_discarded() => {
                if first.layer_selection().is_some_and(|s| s.msdo().is_some()) {
                    Assigned(first.stream_id())
                } else {
                    Physical(xlayer_id)
                }
            }
            None if self.latest.is_some() => Assigned(assignment?.stream_index(xlayer_id)?),
            _ => return None,
        };
        if let Some((old, _)) = self.latest {
            let expected = match (old, assignment) {
                (Physical(x), Some(msdo)) => Assigned(msdo.stream_index(x)?),
                (_, None) => old,
                _ => return None,
            };
            if unit.ends_previous_multistream() || stream != expected {
                return None;
            }
        }
        let frames = group.unwrap_or_default();
        // A lower M output can precede the RAS in this coded extended
        // layer unit. A RAP in another X does not change this stream.
        let access = frames
            .iter()
            .any(|f| random_access_kind(f.header().obu_type));
        let latest = self.latest.map(|(_, id)| id);
        let next = if access {
            Self {
                latest: Some((stream, at)),
                previous: latest,
            }
        } else {
            Self {
                latest: latest.map(|id| (stream, id)),
                previous: self.previous,
            }
        };
        let outputs = frames.iter().filter(|f| f.has_output()).map(move |frame| {
            let reference = if access || leading(frame.header().obu_type) {
                next.previous
            } else {
                latest
            };
            (frame, reference)
        });
        Some((next, outputs))
    }
}

impl Av2TemporalUnit {
    /// Compare the outputs assigned one presentation instant. Pass the
    /// extracted TU when analysing an operating point. The full extended
    /// layer must also stand on its own (§E.7.9).
    ///
    /// Within each X, all pictures are leading or none are (§7.3.6), and
    /// a RAP applies to the whole TU (§7.4.1). The same reference instant
    /// and DispCT therefore apply to every output (§§6.4.12, 6.16.11).
    /// Independent X streams can count from different RAPs.
    pub fn coincident_temporal_point_conflict(&self) -> Option<&Av2MetadataSource> {
        for group in self.extended_layers() {
            let mut points = group.iter().flat_map(Av2CodedFrame::temporal_points);
            if let Some((_, first)) = points.next()
                && let Some((source, _)) =
                    points.find(|(_, p)| p.frame_presentation_time != first.frame_presentation_time)
            {
                return Some(source);
            }
        }
        None
    }
}

/// Implicit pictures released around one frame instruction. The current
/// immediate output or show-existing display is supplied by the instruction
/// itself. Even a hidden reconstruction can release an older picture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Av2ImplicitOutputs<T> {
    pub before: Vec<T>,
    pub after: Vec<T>,
}

impl<T> Av2ImplicitOutputs<T> {
    fn empty() -> Self {
        Self {
            before: Vec::new(),
            after: Vec::new(),
        }
    }
}

/// Tracks independent extended layers across committed temporal units.
/// All temporal layers of one stream share a single output order (§7.21.6).
/// A stream can be absent from any number of units without losing its pending
/// pictures (§7.3.1). All embedded layers participate. The caller chooses
/// which texture and auxiliary pictures to present (§7.21.1).
#[derive(Debug, Clone)]
pub struct Av2OutputOrder<T> {
    position: Option<Av2AssemblyPosition>,
    layers: BTreeMap<u8, StreamOutput<T>>,
    // A preceding standalone X absent from the first MSDO has no
    // assigned decoder context. Only a confirmed end can release it.
    unassigned: Vec<T>,
}

enum Reconfiguration {
    EndSequence,
    AwaitKeys,
    Discontinuity,
}

#[derive(Debug, Clone)]
enum StreamOutput<T> {
    Active(Box<LayerOutput<T>>),
    // After a sample entry change an absent stream has no live slots.
    // Its output IDs are already sorted and bounded by the old DPB.
    AwaitingKey(Vec<T>),
}

impl<T> StreamOutput<T> {
    fn take_pending(&mut self) -> Vec<T> {
        match self {
            Self::Active(layer) => layer.pending.drain(..).map(|p| p.id).collect(),
            Self::AwaitingKey(ids) => std::mem::take(ids),
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct LayerOutput<T> {
    // Sorted by display order. Each implicit picture appears once even if it
    // occupies several slots, so this list is bounded by NumRefFrames.
    pending: Vec<Pending<T>>,
    last_output: [Option<i32>; MAX_NUM_MLAYERS as usize],
    open_limit: Option<i32>,
}

/// Lexicographic form of OrderHint * (max_mlayer_id + 1) + obu_mlayer_id.
/// This also represents the successor of the largest possible 32-bit key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct DisplayPosition {
    hint: i32,
    mlayer: u8,
}

impl DisplayPosition {
    fn successor(self, max_m: u8) -> Self {
        if self.mlayer == max_m {
            // OrderHint is at most 2^29 - 1.
            Self {
                hint: self.hint + 1,
                mlayer: 0,
            }
        } else {
            Self {
                hint: self.hint,
                mlayer: self.mlayer + 1,
            }
        }
    }
}

#[derive(Debug, Clone)]
struct Pending<T> {
    position: DisplayPosition,
    slots: u16,
    id: T,
}

impl<T> Default for Av2OutputOrder<T> {
    fn default() -> Self {
        Self {
            position: None,
            layers: BTreeMap::new(),
            unassigned: Vec::new(),
        }
    }
}

impl<T> Default for LayerOutput<T> {
    fn default() -> Self {
        Self {
            pending: Vec::new(),
            last_output: [None; MAX_NUM_MLAYERS as usize],
            open_limit: None,
        }
    }
}

impl<T> Av2OutputOrder<T> {
    /// Each pending reconstruction owns at least one reference slot in
    /// its extended layer. Multiple slots can refer to the same picture.
    pub const MAX_PENDING_PER_LAYER: usize = crate::frame::NUM_REF_FRAMES;

    /// Output all remaining eligible reconstructions at the end of a complete
    /// bitstream (§§7.1 and 7.21.5). Visit independent streams in logical
    /// stream order and each stream's pictures in display order.
    ///
    /// A segment boundary or the end of a cut recording does not establish
    /// this condition. Keep the tracker for a continuation or discard it.
    pub fn finish(mut self) -> Vec<T> {
        self.flush_streams()
    }

    /// Discard pending displays without emitting output.
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    fn reconfiguration(&self, unit: &Av2TemporalUnit) -> Reconfiguration {
        if !unit.is_closed_random_access() {
            return Reconfiguration::Discontinuity;
        }
        let old = self.position.as_ref().and_then(|p| *p.0);
        let next = *unit.position.0;
        if unit.ends_previous_multistream() || old.map_or(next.is_none(), |c| c.ends_before(next)) {
            Reconfiguration::EndSequence
        } else if old.is_none() || old == next {
            Reconfiguration::AwaitKeys
        } else {
            Reconfiguration::Discontinuity
        }
    }

    /// Whether changing assemblers preserves a continuous bitstream.
    /// A new entry must not bypass the CMVS constraints of §§7.3.1–7.3.2.
    pub fn accepts_reconfiguration(&self, unit: &Av2TemporalUnit) -> bool {
        !matches!(self.reconfiguration(unit), Reconfiguration::Discontinuity)
    }

    /// Observe the first committed TU from a replacement assembler on a
    /// continuous track. A closed sample can omit entire streams. Without
    /// a §7.3.2 boundary each stream releases its own IDs at its next CLK,
    /// even if this happens in a later sample. No reference state transfers.
    /// At a discontinuity use `reset` instead.
    pub fn observe_reconfigured_unit(
        &mut self,
        unit: &Av2TemporalUnit,
        id: impl FnMut(usize) -> T,
    ) -> Option<Vec<Av2ImplicitOutputs<T>>> {
        let before = match self.reconfiguration(unit) {
            Reconfiguration::EndSequence => self.flush_streams(),
            Reconfiguration::AwaitKeys => {
                self.assign_streams(unit);
                self.layers.retain(|_, state| {
                    let ids = state.take_pending();
                    if ids.is_empty() {
                        return false;
                    }
                    *state = StreamOutput::AwaitingKey(ids);
                    true
                });
                Vec::new()
            }
            Reconfiguration::Discontinuity => {
                self.reset();
                return self.observe_unit(unit, id);
            }
        };
        self.advance(unit, id, before)
    }

    fn assign_streams(&mut self, unit: &Av2TemporalUnit) {
        let Some(first) = self
            .position
            .as_ref()
            .and_then(|p| unit.assignment_after(p))
        else {
            return;
        };
        for (x, mut state) in std::mem::take(&mut self.layers) {
            if let Some(stream) = first.stream_index(x) {
                self.layers.insert(stream, state);
            } else {
                self.unassigned.extend(state.take_pending());
            }
        }
    }

    fn flush_streams(&mut self) -> Vec<T> {
        // Logical stream order is stable even when an MSDO renumbers X.
        // Different streams need not have comparable display positions.
        let mut output = std::mem::take(&mut self.unassigned);
        for state in std::mem::take(&mut self.layers).into_values() {
            match state {
                StreamOutput::Active(mut layer) => layer.flush(None, &mut output),
                StreamOutput::AwaitingKey(mut ids) => output.append(&mut ids),
            }
        }
        output
    }

    /// Observe a complete TU in decoding order. The closure supplies a producer
    /// ID for a zero-based index into `unit.frames()`. Results have the same
    /// length and order as that slice. The returned IDs are those of the
    /// implicit reconstructions, including a possible current reconstruction
    /// released during a multi-slot update (§7.23).
    ///
    /// A gap invalidates the inference. Each extended layer starts a fresh
    /// interval at its own CLK, a proven cold open entry, or a restricted
    /// switch affecting every M layer.
    /// Missing history leaves that layer's batches
    /// empty without dropping another stream's proven releases. Returns None
    /// if no layer of the TU can be tracked and no prior release is known.
    /// At a confirmed §7.3.2 boundary the old sequence's outstanding outputs
    /// belong to the first instruction's `before`, ordered by stream ID
    /// then by its own display positions. These proven releases survive even
    /// if the new sequence cannot be tracked.
    pub fn observe_unit(
        &mut self,
        unit: &Av2TemporalUnit,
        id: impl FnMut(usize) -> T,
    ) -> Option<Vec<Av2ImplicitOutputs<T>>> {
        if !self.position.as_ref().is_some_and(|p| unit.follows(p)) {
            self.reset();
        }
        if unit.decode_step() == super::Av2DecodeStep::DiscardLeading {
            self.position = Some(unit.position());
            return None;
        }
        self.assign_streams(unit);
        let previous = if unit.ends_previous_multistream() {
            self.flush_streams()
        } else {
            Vec::new()
        };
        self.advance(unit, id, previous)
    }

    fn advance(
        &mut self,
        unit: &Av2TemporalUnit,
        mut id: impl FnMut(usize) -> T,
        mut previous: Vec<T>,
    ) -> Option<Vec<Av2ImplicitOutputs<T>>> {
        let mut result = Vec::with_capacity(unit.frames().len());
        let mut tracked = false;
        for frames in unit.extended_layers() {
            let first = frames.first()?;
            let stream = first.stream_id();
            let start = result.len();
            if first.is_discarded() {
                result.resize_with(start + frames.len(), Av2ImplicitOutputs::empty);
                continue;
            }
            let mut released = Vec::new();
            if starts_interval(first) {
                let state = self
                    .layers
                    .entry(stream)
                    .or_insert_with(|| StreamOutput::Active(Box::default()));
                if let StreamOutput::AwaitingKey(ids) = state {
                    if first.header().obu_type == Kind::ClosedLoopKey {
                        released = std::mem::take(ids);
                    }
                    *state = StreamOutput::Active(Box::default());
                }
            }
            if let Some(StreamOutput::Active(layer)) = self.layers.get_mut(&stream) {
                for (i, frame) in frames.iter().enumerate() {
                    // Conflicts already fail assembly. A partial caller
                    // history cannot establish any additional releases.
                    let Ok(Some(batch)) = layer.advance(frame, i == 0, id(start + i)) else {
                        break;
                    };
                    result.push(batch);
                }
            }
            if result.len() == start + frames.len() {
                tracked = true;
                if !released.is_empty() {
                    released.append(&mut result[start].before);
                    result[start].before = released;
                }
            } else {
                self.layers.remove(&stream);
                result.truncate(start);
                result.resize_with(start + frames.len(), Av2ImplicitOutputs::empty);
            }
        }
        self.position = Some(unit.position());
        if !previous.is_empty() {
            let first = result.first_mut()?;
            previous.append(&mut first.before);
            first.before = previous;
            tracked = true;
        }
        tracked.then_some(result)
    }
}

// §5.18.2 resets OrderHint and makes all old slots of dependent layers
// ineligible. With an independent M layer there may still be prior outputs.
fn starts_interval(frame: &Av2CodedFrame) -> bool {
    let header = frame.header();
    let seq = frame.config().syntax();
    frame.starts_reconstruction()
        || (frame.info().restricted_prediction_switch == Some(true)
            && (0..=seq.prefix.max_mlayer_id).all(|m| seq.layer_present(m, header.mlayer_id())))
}

/// §§7.3.2 and 7.4.3 release the entire old queue before the new CLK.
/// The pending list is already in the order used by flush(None). Check
/// §6.16.7 against a copy of this stream's old clock without consuming
/// any pictures or carrying ticks into the next sequence.
pub(super) fn validate_pending(layer: &super::config::Layer) -> crate::errors::Av2CodecResult<()> {
    if let Some(output) = &layer.output {
        let mut previous = layer.last_timecode;
        for picture in &output.pending {
            picture.id.emit(&mut previous)?;
        }
    }
    Ok(())
}

/// Validate while the TU can still be rejected. Production uses clock
/// timestamps and the same transitions later replayed by observe_unit.
/// A partial join cannot establish the high bits of earlier display hints.
pub(super) fn validate(
    parameters: &mut super::config::Parameters,
    unit: &Av2TemporalUnit,
) -> crate::errors::Av2CodecResult<()> {
    // Open entry eligibility depends on the entire unit. Delay output and
    // timecode validation until it is known, before publishing any frame.
    for frames in unit.extended_layers() {
        let first = &frames[0];
        if first.is_discarded() {
            continue;
        }
        let layer = parameters.layer(first.header().xlayer_id());
        if layer.output.is_none() && starts_interval(first) {
            layer.output = Some(Box::default());
        }
        for (index, frame) in frames.iter().enumerate() {
            validate_frame(
                &mut layer.output,
                &mut layer.last_timecode,
                frame,
                index == 0,
                unit.obus[frame.indices.start].offset,
            )?;
        }
    }
    Ok(())
}

fn validate_frame(
    state: &mut Option<Box<LayerOutput<super::metadata::OutputTimes>>>,
    previous: &mut Option<crate::metadata::Av2ResolvedTimecode>,
    frame: &Av2CodedFrame,
    first: bool,
    offset: usize,
) -> crate::errors::Av2CodecResult<()> {
    let times = frame.metadata.output;
    let batch = if let Some(order) = state {
        let Some(batch) = order
            .advance(frame, first, times)
            .map_err(|e| e.at(offset))?
        else {
            *state = None;
            *previous = None;
            return Ok(());
        };
        batch
    } else {
        Av2ImplicitOutputs::empty()
    };
    for pending in batch.before {
        pending.emit(previous)?;
    }
    if matches!(
        frame.output(),
        Av2Output::Immediate | Av2Output::ShowExisting
    ) {
        times.emit(previous)?;
    }
    for pending in batch.after {
        pending.emit(previous)?;
    }
    Ok(())
}

impl<T> LayerOutput<T> {
    fn advance(
        &mut self,
        frame: &Av2CodedFrame,
        first: bool,
        id: T,
    ) -> Result<Option<Av2ImplicitOutputs<T>>, Problem> {
        let header = frame.header();
        let kind = header.obu_type;
        let seq = frame.config().syntax();
        let max_m = seq.prefix.max_mlayer_id;
        let m = header.mlayer_id();
        let info = frame.info();
        let (Some(transition), Some(hint), Some(mut refresh)) = (
            frame.output_transition,
            info.display_order_hint(),
            info.refresh_mask(),
        ) else {
            return Ok(None);
        };
        let mut result = Av2ImplicitOutputs::empty();
        if first && kind == Kind::ClosedLoopKey {
            self.flush(None, &mut result.before);
            self.open_limit = None;
            self.last_output.fill(None);
        } else if first
            && !leading(kind)
            && let Some(limit) = self.open_limit.take()
        {
            // §7.21.5 compares the unscaled hint. This excludes every embedded
            // layer of the OLK's own TU, even if its first M layer was absent.
            self.flush(Some(limit), &mut result.before);
        }

        // A hidden OLK can be followed by the actual output, including SEF.
        // All embedded output layers in the TU share one hint (§7.3.6).
        if frame.after_long_term_prefix {
            self.open_limit = None;
        }
        if kind == Kind::OpenLoopKey
            || (!first
                && !leading(kind)
                && self.open_limit.is_some()
                && frame.output() != Av2Output::NotOutput)
        {
            self.open_limit = Some(hint);
        }
        self.pending.retain_mut(|entry| {
            entry.slots &= transition.available();
            entry.slots != 0
        });
        if info.restricted_prediction_switch == Some(true) {
            // §5.18.2 invokes output_frame_buffers in reference slot order
            // for each affected picture. That may also release lower and
            // consecutive pictures from independent embedded layers.
            let mut restricted = transition.restricted;
            while restricted != 0 {
                let bit = 1 << restricted.trailing_zeros();
                restricted &= !bit;
                self.release_slot(bit, max_m, &mut result.before);
            }
            for layer in 0..=max_m {
                if seq.layer_present(layer, m) {
                    self.last_output[usize::from(layer)] = None;
                }
            }
        }

        let position = DisplayPosition {
            hint,
            mlayer: transition.output_mlayer,
        };
        let mut insert = (frame.output() == Av2Output::Implicit).then_some(id);
        while refresh != 0 {
            let bit = 1 << refresh.trailing_zeros();
            refresh &= !bit;
            // §7.23 invokes output_frame_buffers(i) before writing slot i.
            self.release_slot(bit, max_m, &mut result.before);
            if transition.stored & bit == 0 {
                continue;
            }
            if let Some(id) = insert.take() {
                self.check_hint(hint, m)?;
                let at = self.pending.partition_point(|p| p.position < position);
                self.pending.insert(
                    at,
                    Pending {
                        position,
                        slots: bit,
                        id,
                    },
                );
            } else if frame.output() == Av2Output::Implicit
                && let Some(entry) = self.pending.iter_mut().find(|p| p.position == position)
            {
                // A previous overwrite may already have released this picture.
                entry.slots |= bit;
            }
        }
        if insert.is_some() {
            return Ok(None);
        }
        if matches!(
            frame.output(),
            Av2Output::Immediate | Av2Output::ShowExisting
        ) {
            if !seq.prefix.monotonic_output_order_flag {
                self.check_hint(hint, m)?;
            }
            // An explicit SEF hint uses the current M layer, and does not
            // consume the selected reference's implicit output (§7.21.4).
            self.release_while(|p| p < position, &mut result.before);
            self.last_output[usize::from(m)] = Some(hint);
            self.release_successive(position, max_m, &mut result.after);
        }
        Ok(Some(result))
    }

    // §7.3.6 orders coded output frame units separately for each X and M.
    // A derived SEF belongs to the instruction's M for this constraint, even
    // though §7.2 uses the original picture's M for output_frame_buffers.
    fn check_hint(&self, hint: i32, mlayer: u8) -> Result<(), Problem> {
        let position = DisplayPosition { hint, mlayer };
        if hint < 0
            || self.last_output[usize::from(mlayer)].is_some_and(|last| hint <= last)
            || self.pending.iter().any(|p| p.position == position)
        {
            return Err(Problem::OutputOrder { mlayer, hint });
        }
        Ok(())
    }

    fn flush(&mut self, limit: Option<i32>, output: &mut Vec<T>) {
        self.release_while(|p| limit.is_none_or(|limit| p.hint < limit), output);
    }

    fn release_while(
        &mut self,
        mut test: impl FnMut(DisplayPosition) -> bool,
        output: &mut Vec<T>,
    ) {
        while self.pending.first().is_some_and(|p| test(p.position)) {
            self.release(0, output);
        }
    }

    fn release(&mut self, index: usize, output: &mut Vec<T>) {
        let next = self.pending.remove(index);
        self.last_output[usize::from(next.position.mlayer)] = Some(next.position.hint);
        output.push(next.id);
    }

    fn release_slot(&mut self, bit: u16, max_m: u8, output: &mut Vec<T>) {
        if let Some(old) = self.pending.iter().find(|p| p.slots & bit != 0) {
            let target = old.position;
            self.release_while(|p| p <= target, output);
            self.release_successive(target, max_m, output);
        }
    }

    fn release_successive(&mut self, mut prev: DisplayPosition, max_m: u8, output: &mut Vec<T>) {
        // A derived SEF can use a lower M layer with the same hint as an
        // independent pending picture. Only the exact successor qualifies.
        loop {
            let next = prev.successor(max_m);
            let Some(index) = self.pending.iter().position(|p| p.position == next) else {
                break;
            };
            self.release(index, output);
            prev = next;
        }
    }
}
