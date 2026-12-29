//! Reference metadata for the frame header (§§5.18.2, 7.7, 7.8 and 7.23).
//! No picture samples, motion fields or arithmetic decoder state are retained.

use crate::{
    assembly::Av2CodedFrame,
    errors::{Av2CodecError, Av2CodecResult},
    obu::{Av2ObuHeader, Av2ObuType as Kind},
    seq::Av2SequenceHeader,
};

use super::{Av2FrameInfo, Av2ReferenceSnapshot, Av2ReferenceState, ReferencePicture};

pub(super) const RESTRICTED_OH: i32 = -1;
pub(crate) const NUM_REF_FRAMES: usize = 16;
pub(crate) const REFS_PER_FRAME: u8 = 7;
const PRIMARY_REF_NONE: u8 = 7;
const DISPLAY_ORDER_HINT_BITS: u32 = 30;
const DIST_WEIGHT_BITS: u32 = 6;
const DIST_SCORE_LOOKUP: [i32; 7] = [0, 64, 96, 112, 120, 124, 126];

/// Producer identities selected by a completed frame. A repeated reference
/// keeps its original position. A missing producer leaves a hole in the list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Av2FrameSources<T> {
    /// The original picture displayed by a show-existing instruction.
    ShowExisting(T),
    /// The picture's reference list, empty for intra pictures.
    References(Vec<Option<T>>),
}

/// Associates application IDs with the codec's reference buffers. Keep one
/// instance per `frame.stream_id()` and reset it on a gap, failed assembly
/// or coded multistream sequence boundary.
#[derive(Debug, Clone)]
pub struct Av2ReferenceSources<T> {
    state: Av2ReferenceState,
    producers: [Option<T>; NUM_REF_FRAMES],
    snapshot: Option<Av2ReferenceSnapshot>,
}

impl<T> Default for Av2ReferenceSources<T> {
    fn default() -> Self {
        Self {
            state: Av2ReferenceState::default(),
            producers: [const { None }; NUM_REF_FRAMES],
            snapshot: None,
        }
    }
}

impl<T> Av2ReferenceSources<T> {
    /// Like `snapshot`, with the current frame's validated §7.6 mapping.
    /// The declaration offsets and OBU headers themselves never change.
    pub fn snapshot_for(&mut self, frame: &Av2CodedFrame) -> Av2ReferenceSnapshot {
        let layers = super::ParameterLayers::new(
            frame.header(),
            frame.config().sequence(),
            frame.config().multi_frame(),
        );
        // A fresh, local frame needs no mapping. Its initial snapshot
        // still represents the unknown history before the first picture.
        if self.state.layers != Some(layers)
            && (self.state.layers.is_some() || !layers.permitted(None))
        {
            self.state.layers = Some(layers);
            self.snapshot = None;
        }
        let mut snapshot = self.snapshot();
        if let Some(projected) = self.state.leading_context(frame.is_discarded()) {
            snapshot.advance(&self.state, &projected);
        }
        snapshot
    }

    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Capture the syntax state just before the next call to `observe`.
    /// Tracking history costs no heap storage until the first snapshot.
    pub fn snapshot(&mut self) -> Av2ReferenceSnapshot {
        self.snapshot
            .get_or_insert_with(|| Av2ReferenceSnapshot::new(&self.state))
            .clone()
    }
}

impl<T: Clone> Av2ReferenceSources<T> {
    /// Observe once in decoding order. The first picture flag is per extended
    /// layer within the TU. Resolve before refresh, including when the current
    /// picture overwrites one of its own references. None means the selected
    /// SEF source or the entire implicit reference list is unavailable,
    /// or the assembler discarded this leading picture.
    pub fn observe(
        &mut self,
        frame: &Av2CodedFrame,
        first_picture_in_tu: bool,
        producer: T,
    ) -> Option<Av2FrameSources<T>> {
        if frame.is_discarded() {
            return None;
        }
        let before = self.snapshot.as_ref().map(|_| self.state.clone());
        self.state.prepare_frame(frame, first_picture_in_tu);
        let resolve = |slot: u8| {
            let i = usize::from(slot);
            self.state.slots[i]?;
            self.producers[i].clone()
        };
        let info = frame.info();
        let sources = if let Some(slot) = info.frame_to_show_map_idx {
            resolve(slot)
                .filter(|_| !info.missing_reference_history())
                .map(Av2FrameSources::ShowExisting)
        } else {
            info.reference_slots().map(|slots| {
                Av2FrameSources::References(slots.iter().copied().map(resolve).collect())
            })
        };
        let stored = self.state.commit_frame(frame, first_picture_in_tu);
        if let (Some(snapshot), Some(before)) = (&mut self.snapshot, before) {
            snapshot.advance(&before, &self.state);
        }
        for (i, source) in self.producers.iter_mut().enumerate() {
            if self.state.slots[i].is_none() {
                *source = None;
            } else if stored & (1 << i) != 0 {
                *source = Some(producer.clone());
            }
        }
        sources
    }
}

fn slot_mask(seq: &Av2SequenceHeader) -> u16 {
    ((1u32 << seq.reference_slots()) - 1) as u16
}

impl Av2FrameInfo {
    pub(crate) fn long_term_id(&self) -> Option<u8> {
        self.long_term_id_plus_1?.checked_sub(1)
    }

    pub(crate) fn declared_long_term_ids(&self) -> u128 {
        self.ref_long_term_id
            .iter()
            .fold(0, |ids, &id| ids | (1 << id))
    }
}

impl super::OpenRefresh {
    fn long_term_ids(&self) -> u128 {
        self.declared.iter().fold(0, |all, &ids| all | ids)
    }
}

pub(crate) fn leading(kind: Kind) -> bool {
    matches!(
        kind,
        Kind::LeadingTileGroup | Kind::LeadingTip | Kind::LeadingSef
    )
}

fn valid_size((w, h): (u32, u32), (rw, rh): (u32, u32)) -> bool {
    2 * w >= rw && 2 * h >= rh && w <= 16 * rw && h <= 16 * rh
}

fn area_log2((w, h): (u32, u32)) -> i32 {
    (u64::from(w) * u64::from(h)).ilog2() as i32
}

pub(crate) fn distance(a: i32, b: i32) -> i32 {
    match (a == RESTRICTED_OH, b == RESTRICTED_OH) {
        (true, true) => 0,
        (true, false) => 127,
        (false, true) => -127,
        (false, false) => (a - b).clamp(-127, 127),
    }
}

/// A projection of the map for one frame. It is never committed by an
/// inspecting reader or by a frame that still awaits a continuation.
pub(super) struct ReferenceView<'a> {
    state: Av2ReferenceState,
    seq: &'a Av2SequenceHeader,
    header: Av2ObuHeader,
    allowed: u16,
}

/// One committed instruction seen from §§5.18.2, 7.2 and 7.23. Slot masks
/// describe the same reference state as the frame parser and producer map.
#[derive(Debug, Clone, Copy)]
pub(crate) struct OutputTransition {
    /// Physical references after OLK invalidation. Restricted long-term
    /// pictures still participate in RAS imports and inferred refresh.
    pub occupied: u16,
    /// References already restricted before this instruction.
    previously_restricted: u16,
    /// Slots whose order hints become restricted during this instruction.
    pub restricted: u16,
    /// Slots written with a valid copy of this reconstruction.
    pub stored: u16,
    /// Slots containing a bridge before this instruction refreshes them.
    pub bridge_slots: u16,
    /// Original reference dimensions, before the minimum in §5.18.4.2.
    pub bridge_source: Option<BridgeSource>,
    /// Distinct key and bridge samples still referenced after this instruction.
    pub retained_samples: u64,
    /// A derived SEF orders the selected picture using its original M layer.
    pub output_mlayer: u8,
}

impl OutputTransition {
    /// Available for ordering before this instruction applies a new restriction.
    pub(crate) fn available(self) -> u16 {
        self.occupied & !self.previously_restricted
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct BridgeSource {
    pub size: (u32, u32),
    pub kind: Kind,
    /// Reference samples retained by live key and bridge pictures, counting
    /// aliases only once and including the §5.18.4.4 bridge padding.
    pub retained_samples: u64,
}

impl Av2ReferenceState {
    /// §7.4.4. An imported CLK did not start the sequence containing
    /// discarded leading pictures. Its empty slots tell us nothing about
    /// their original DPB. Keep the committed map intact for regular frames.
    pub(crate) fn leading_context(&self, discarded: bool) -> Option<Self> {
        if !discarded {
            return None;
        }
        let mut known = self.known;
        for (index, slot) in self.slots.iter().enumerate() {
            if slot.is_none() {
                known &= !(1 << index);
            }
        }
        (known != self.known).then(|| Self {
            known,
            ..self.clone()
        })
    }

    fn long_term_layers(&self, seq: &Av2SequenceHeader, id: u8) -> impl Iterator<Item = u8> {
        self.slots[..usize::from(seq.reference_slots())]
            .iter()
            .flatten()
            .filter(move |p| p.long_term_id == Some(id))
            .map(|p| p.header.mlayer_id())
    }

    pub(crate) fn has_long_term(&self, seq: &Av2SequenceHeader, h: Av2ObuHeader, id: u8) -> bool {
        // §7.4.4. At random access the supplied picture must belong to
        // the OLK layer or to one of its dependent layers.
        self.long_term_layers(seq, id)
            .any(|m| h.obu_type != Kind::OpenLoopKey || seq.layer_present(m, h.mlayer_id()))
    }

    pub(crate) fn bind_parameters(
        &mut self,
        header: Av2ObuHeader,
        config: &crate::assembly::Av2FrameConfig,
    ) {
        self.layers = Some(super::ParameterLayers::new(
            header,
            config.sequence(),
            config.multi_frame(),
        ));
    }

    /// §7.4.4 checks which pictures survive until the first regular frame
    /// in a *later* TU, before prepare() invalidates the old reference map.
    pub(crate) fn check_open_references(&self, seq: &Av2SequenceHeader) -> Av2CodecResult<()> {
        let Some(keep) = &self.open_refresh else {
            return Ok(());
        };
        for m in 0..=seq.prefix.max_mlayer_id {
            let declared = keep.declared[usize::from(m)];
            let surviving = keep.surviving[usize::from(m)];
            if declared == 0 && surviving == 0 {
                continue;
            }
            let mut observed = 0u128;
            for (i, slot) in self.slots.iter().enumerate() {
                if surviving & (1 << i) != 0
                    && let Some(p) = slot
                    && let Some(id) = p.long_term_id
                    && seq.layer_present(p.header.mlayer_id(), m)
                {
                    observed |= 1 << id;
                }
            }
            // At a cold join, unobserved slots may have been supplied
            // externally. Duplicates in ref_long_term_id count only once.
            let missing = observed & !declared;
            let extra = declared & !observed;
            let unknown = surviving & !self.known;
            if missing != 0 || extra.count_ones() > unknown.count_ones() {
                let mismatch = if missing != 0 { missing } else { extra };
                return Err(Av2CodecError::invalid(
                    "ref_long_term_id",
                    mismatch.trailing_zeros(),
                ));
            }
        }
        Ok(())
    }

    fn prepare(
        &mut self,
        seq: &Av2SequenceHeader,
        h: Av2ObuHeader,
        first: bool,
        restricted: bool,
    ) -> u16 {
        let kind = h.obu_type;
        if kind == Kind::ClosedLoopKey {
            if first {
                self.slots.fill(None);
                self.known = slot_mask(seq);
            }
            self.open_refresh = None;
        } else if first
            && !leading(kind)
            && let Some(keep) = self.open_refresh.take()
        {
            // §§5.18.2, 7.4.4. The first regular frame cannot see a leading
            // frame's updates or any unlisted pre-OLK references. With no
            // long-term dependencies this also resolves unknown join history.
            let long_term = keep.long_term_ids();
            for (i, picture) in self.slots.iter_mut().enumerate() {
                if keep.refreshed & (1 << i) != 0 {
                    continue;
                }
                if let Some(p) = picture
                    && !p.long_term_id.is_some_and(|id| long_term & (1 << id) != 0)
                {
                    *picture = None;
                }
            }
            if long_term == 0 {
                self.known |= slot_mask(seq) & !keep.refreshed;
            }
        }
        let mut newly_restricted = 0;
        if restricted {
            for (i, slot) in self.slots.iter_mut().enumerate() {
                if let Some(p) = slot
                    && p.order_hint != RESTRICTED_OH
                    && seq.layer_present(p.header.mlayer_id(), h.mlayer_id())
                {
                    newly_restricted |= 1 << i;
                    p.order_hint = RESTRICTED_OH;
                }
            }
        }
        newly_restricted
    }

    /// Track a completed assembler frame for a subsequent contextual inspection.
    /// Use one state per `frame.stream_id()`. Discard it on discontinuity.
    pub fn observe(&mut self, frame: &Av2CodedFrame, first_picture_in_tu: bool) {
        if !frame.is_discarded() {
            self.prepare_frame(frame, first_picture_in_tu);
            self.commit_frame(frame, first_picture_in_tu);
        }
    }

    /// Keep pre-switch releases separate from §7.23 overwrites. Both must be
    /// processed in slot order, including multi-slot refreshes.
    pub(crate) fn output_transition(
        &mut self,
        frame: &Av2CodedFrame,
        first_picture_in_tu: bool,
    ) -> Av2CodecResult<Option<OutputTransition>> {
        let restricted = self.prepare_frame(frame, first_picture_in_tu);
        let mut occupied = 0;
        let mut previously_restricted = 0;
        let mut bridge_slots = 0;
        for (i, slot) in self.slots.iter().enumerate() {
            if let Some(p) = slot {
                occupied |= 1 << i;
                if p.order_hint == RESTRICTED_OH && restricted & (1 << i) == 0 {
                    previously_restricted |= 1 << i;
                }
            }
            if slot.is_some_and(|p| p.header.obu_type == Kind::BridgeFrame) {
                bridge_slots |= 1 << i;
            }
        }
        let info = frame.info();
        let bridge_source = info.bridge_frame_ref_idx.and_then(|index| {
            let source = self.slots[usize::from(index)]?;
            Some(BridgeSource {
                size: source.size,
                kind: source.header.obu_type,
                retained_samples: self.retained_samples(frame.config().syntax()),
            })
        });
        // §6.17.2 constrains ref_frame_idx, including derived and bridge
        // indices. A SEF selects an output picture, not a prediction source.
        // The active sequence already fixes profile, bit depth and sampling.
        if info.frame_to_show_map_idx.is_none()
            && let (Some(color), Some(slots)) = (frame.config().color(), info.reference_slots())
        {
            for &slot in slots {
                if let Some(reference) = self.slots[usize::from(slot)].and_then(|p| p.color)
                    && color.conflicts_with(reference)
                {
                    return Err(Av2CodecError::invalid("ref_frame_idx", slot));
                }
            }
        }
        let output_mlayer = match (info.frame_to_show_map_idx, info.sef_order_hint) {
            (Some(slot), None) => self.slots[usize::from(slot)].map(|p| p.header.mlayer_id()),
            _ => Some(frame.header().mlayer_id()),
        };
        // Even an unresolved join updates the parser's knowledge of the
        // reference map. It does not establish an output-order constraint.
        let stored = self.commit_frame(frame, first_picture_in_tu);
        if info.missing_reference_history() {
            return Ok(None);
        }
        Ok(output_mlayer.map(|output_mlayer| OutputTransition {
            occupied,
            previously_restricted,
            restricted,
            stored,
            bridge_slots,
            bridge_source,
            retained_samples: self.retained_samples(frame.config().syntax()),
            output_mlayer,
        }))
    }

    // Count identities rather than aliases. The reconstruction backend
    // retains native keys separately and may pad each bridge to an 8x8 grid.
    fn retained_samples(&self, seq: &Av2SequenceHeader) -> u64 {
        let mut seen = 0u32;
        let mut retained_samples = 0;
        for p in self.slots.iter().flatten() {
            if seen & (1 << p.identity) != 0 {
                continue;
            }
            seen |= 1 << p.identity;
            let (w, h) = p.size;
            retained_samples += match p.header.obu_type {
                Kind::BridgeFrame => {
                    seq.reference_samples(w.next_multiple_of(8), h.next_multiple_of(8))
                }
                Kind::ClosedLoopKey | Kind::OpenLoopKey => seq.reference_samples(w, h),
                _ => 0,
            };
        }
        retained_samples
    }

    fn prepare_frame(&mut self, frame: &Av2CodedFrame, first_picture_in_tu: bool) -> u16 {
        self.bind_parameters(frame.header(), frame.config());
        self.prepare(
            frame.config().syntax(),
            frame.header(),
            first_picture_in_tu,
            frame.info().restricted_prediction_switch == Some(true),
        )
    }

    // Return only newly populated slots. Key and switch refresh masks can
    // also invalidate slots, and incomplete inputs can leave slots unknown.
    fn commit_frame(&mut self, frame: &Av2CodedFrame, first_picture_in_tu: bool) -> u16 {
        let h = frame.header();
        let kind = h.obu_type;
        let seq = frame.config().syntax();
        let info = frame.info();
        if let Some(index) = info.frame_to_show_map_idx {
            if let Some(selected) = self.slots[usize::from(index)] {
                for p in self
                    .slots
                    .iter_mut()
                    .flatten()
                    .filter(|p| p.identity == selected.identity)
                {
                    p.shown = true;
                }
            }
            return 0;
        }
        let Some(mask) = info.refresh_mask() else {
            // Refresh of a RAS frame may depend on unknown long-term slots.
            *self = Self::default();
            return 0;
        };
        if frame.after_long_term_prefix {
            self.open_refresh = None;
        }
        if kind == Kind::OpenLoopKey {
            let m = usize::from(h.mlayer_id());
            let keep = self.open_refresh.get_or_insert_default();
            keep.declared[m] = info.declared_long_term_ids();
            if seq.sequence_inter_config.long_term_frame_id_bits != 0 {
                keep.surviving[m] = slot_mask(seq);
            }
        }
        if let Some(keep) = &mut self.open_refresh {
            if kind == Kind::OpenLoopKey || (!first_picture_in_tu && !leading(kind)) {
                keep.refreshed |= mask;
            }
            for surviving in &mut keep.surviving {
                *surviving &= !mask;
            }
        }
        if mask == 0 {
            return 0;
        }
        let mut filter_classes = [0; 3];
        let mut ccso_sizes = [None; 3];
        if let Some(tools) = &info.tools {
            if let Some(lr) = &tools.restoration {
                for (count, p) in filter_classes.iter_mut().zip(&lr.planes) {
                    *count = p.class_count;
                }
            }
            if let Some(params) = &tools.ccso {
                ccso_sizes = params.saved_sizes();
            }
        }
        // The spec's monotonically increasing RefCounter is used solely for
        // equality. A free live identity is equivalent and cannot wrap.
        let used = self
            .slots
            .iter()
            .flatten()
            .fold(0u32, |v, p| v | (1 << p.identity));
        let reference = (|| {
            let references = info.reference_slots()?;
            let mut restricted_refs = 0;
            for (pos, &slot) in references.iter().enumerate() {
                let Some(picture) = self.slots[usize::from(slot)] else {
                    continue;
                };
                if picture.order_hint == RESTRICTED_OH {
                    restricted_refs |= 1 << pos;
                }
            }
            Some(ReferencePicture {
                identity: used.trailing_ones() as u8,
                header: h,
                color: frame.config().color(),
                size: info.coded_size(
                    seq,
                    frame
                        .config()
                        .multi_frame()
                        .and_then(|m| m.multi_frame_header()),
                )?,
                order_hint: info.display_order_hint()?,
                long_term_id: info.long_term_id(),
                showable: info.immediate_output_frame || info.implicit_output_frame,
                shown: info.immediate_output_frame,
                scaled_prediction: info.scaled_prediction,
                inter: info.frame_is_inter == Some(true)
                    || kind.is_tip_frame()
                    || kind == Kind::BridgeFrame,
                quantization: info.reference_quantization()?,
                ref_count: references.len() as u8,
                restricted_refs,
                filter_classes,
                ccso_sizes,
            })
        })();
        let first_only = matches!(
            kind,
            Kind::ClosedLoopKey | Kind::OpenLoopKey | Kind::Switch | Kind::RasFrame
        );
        let mut stored = 0;
        for (i, p) in self.slots.iter_mut().enumerate() {
            let bit = 1 << i;
            if mask & bit == 0 {
                continue;
            }
            let invalidate = first_only && i != mask.trailing_zeros() as usize;
            *p = if invalidate { None } else { reference };
            if p.is_some() {
                stored |= bit;
            }
            if invalidate || p.is_some() {
                self.known |= bit;
            } else {
                self.known &= !bit;
            }
        }
        stored
    }
}

impl<'a> ReferenceView<'a> {
    pub(super) fn new(
        previous: Option<&Av2ReferenceState>,
        seq: &'a Av2SequenceHeader,
        header: Av2ObuHeader,
        first: bool,
        restricted: bool,
    ) -> Self {
        let mut state = previous.cloned().unwrap_or_default();
        state.prepare(seq, header, first, restricted);
        let allowed = if !first && !leading(header.obu_type) {
            state.open_refresh.map_or(u16::MAX, |keep| keep.refreshed)
        } else {
            u16::MAX
        };
        Self {
            state,
            seq,
            header,
            allowed: allowed & slot_mask(seq),
        }
    }

    fn eligible(&self, i: usize, p: &ReferencePicture) -> bool {
        self.allowed & (1 << i) != 0 && self.seq.allows_reference(self.header, p.header)
    }

    /// A complete sequential map must contain every long-term ID named at
    /// random access. At a join those slots may be supplied externally.
    pub(super) fn may_have_long_term(&self, id: u8) -> bool {
        let mask = slot_mask(self.seq);
        // In sequential decoding dependency and survival are checked at the
        // first regular frame of a later TU, after any leading refreshes.
        self.state.known & mask != mask
            || self.state.long_term_layers(self.seq, id).next().is_some()
    }

    fn first_slot(&self, i: usize, p: &ReferencePicture) -> bool {
        !self.state.slots[..i]
            .iter()
            .flatten()
            .any(|q| q.identity == p.identity)
    }

    pub(super) fn reference(
        &self,
        index: u8,
        info: &Av2FrameInfo,
    ) -> Av2CodecResult<Option<ReferencePicture>> {
        let i = usize::from(index);
        let bit = 1 << i;
        let output = self.header.obu_type.is_sef();
        let field = if output {
            "frame_to_show_map_idx"
        } else {
            "ref_frame_idx"
        };
        let invalid = || Av2CodecError::invalid(field, index);
        // AllowedFrames masks the implicit ranking in §7.7. Explicit
        // references may also address listed long-term pictures (§7.4.4),
        // including a CLK supplied before an imported OLK at a RAS.
        let listed = if self.header.obu_type == Kind::RasFrame {
            Some(info.declared_long_term_ids())
        } else if self.allowed & bit == 0 {
            Some(
                self.state
                    .open_refresh
                    .as_ref()
                    .map_or(0, super::OpenRefresh::long_term_ids),
            )
        } else {
            None
        };
        if listed == Some(0) {
            return Err(invalid());
        }
        let Some(p) = self.state.slots[i] else {
            return if self.state.known & bit == 0 {
                Ok(None)
            } else {
                Err(invalid())
            };
        };
        // §§5.18.2, 6.17.2 and 7.21.6. SEF selects a processed picture
        // for output. The M/T dependency maps constrain prediction sources,
        // while access-point restrictions (§7.4.4) apply to both paths.
        let eligible = if output {
            p.order_hint != RESTRICTED_OH
        } else {
            self.seq.allows_reference(self.header, p.header)
        };
        if !eligible
            || listed.is_some_and(|ids| !p.long_term_id.is_some_and(|id| ids & (1 << id) != 0))
        {
            return Err(invalid());
        }
        Ok(Some(p))
    }

    pub(super) fn order_hint(&self, lsb: u16, restricted: bool) -> Av2CodecResult<i32> {
        let low = i32::from(lsb);
        if self.header.obu_type == Kind::ClosedLoopKey || restricted {
            return Ok(low);
        }
        let max = self
            .state
            .slots
            .iter()
            .flatten()
            .filter(|p| p.showable && self.seq.allows_reference(self.header, p.header))
            .map(|p| p.order_hint)
            .max()
            .unwrap_or(0)
            .max(0);
        let bits = u32::from(
            self.seq
                .sequence_inter_config
                .order_hint_bits_minus_1
                .unwrap_or_default(),
        ) + 1;
        let offset = max - (1 << (bits - 1)) - low;
        let order = if offset >= 0 {
            low + (((offset >> bits) + 1) << bits)
        } else {
            low
        };
        if order >= 1 << (DISPLAY_ORDER_HINT_BITS - 1)
            || (self.seq.sequence_inter_config.long_term_frame_id_bits > 0
                && matches!(self.header.obu_type, Kind::OpenLoopKey | Kind::RasFrame)
                && order >= 1 << bits)
        {
            return Err(Av2CodecError::invalid("OrderHint", order as u32));
        }
        Ok(order)
    }

    pub(super) fn refresh(&self, info: &Av2FrameInfo) -> Av2CodecResult<Option<u16>> {
        let mask = slot_mask(self.seq);
        let params = info.parameters.as_ref();
        let kind = self.header.obu_type;
        let refresh = if let Some(flags) = params.and_then(|p| p.refresh_frame_flags) {
            flags
        } else if let Some(index) = params.and_then(|p| p.frame_to_refresh) {
            1 << index
        } else if kind == Kind::ClosedLoopKey {
            mask
        } else if kind == Kind::RasFrame {
            // §7.4.5. A RAS can follow hidden OLKs at entry. Its
            // retention set is determined once all listed keys are supplied;
            // the other (possibly unknown) slots are refreshed.
            if self.state.known & mask != mask
                && info
                    .ref_long_term_id
                    .iter()
                    .any(|&id| !self.state.has_long_term(self.seq, self.header, id))
            {
                return Ok(None);
            }
            self.state
                .slots
                .iter()
                .enumerate()
                .fold(mask, |flags, (i, p)| {
                    if p.and_then(|p| p.long_term_id)
                        .is_some_and(|id| info.ref_long_term_id.contains(&id))
                    {
                        flags & !(1 << i)
                    } else {
                        flags
                    }
                })
        } else if let Some(index) = info
            .bridge_frame_ref_idx
            .filter(|_| params.is_some_and(|p| p.bridge_frame_overwrite_flag == Some(false)))
        {
            1 << index
        } else {
            0
        };
        if (refresh == 0 && !info.immediate_output_frame)
            || (leading(kind)
                && self
                    .state
                    .open_refresh
                    .is_some_and(|keep| refresh & keep.refreshed != 0))
        {
            return Err(Av2CodecError::invalid("refresh_frame_flags", refresh));
        }
        if kind == Kind::RasFrame
            && self.state.slots.iter().enumerate().any(|(i, p)| {
                refresh & (1 << i) == 0
                    && p.is_some_and(|p| {
                        p.long_term_id.is_none()
                            && self
                                .seq
                                .layer_present(p.header.mlayer_id(), self.header.mlayer_id())
                    })
            })
        {
            return Err(Av2CodecError::invalid("refresh_frame_flags", refresh));
        }
        Ok(Some(refresh))
    }

    // §7.7. Before frame_size_with_refs, size=None. Repeat the ranking
    // afterwards with the actual size, then append restricted references.
    pub(super) fn implicit(&self, order: i32, size: Option<(u32, u32)>) -> Option<Vec<u8>> {
        if self.allowed & !self.state.known != 0 {
            return None;
        }
        let distinct = self.state.slots.iter().enumerate().filter_map(|(i, p)| {
            let p = p.as_ref()?;
            (p.order_hint != RESTRICTED_OH && self.eligible(i, p) && self.first_slot(i, p))
                .then_some((i, p))
        });
        let max = distinct
            .clone()
            .map(|(_, p)| p.order_hint)
            .max()
            .unwrap_or_default();
        let mut ranked = Vec::with_capacity(usize::from(self.seq.reference_slots()));
        for (i, p) in distinct {
            if size.is_some_and(|s| !valid_size(s, p.size)) {
                continue;
            }
            let d = distance(order, p.order_hint);
            let t = d.abs() + i32::from(self.header.mlayer_id()) - i32::from(p.header.mlayer_id());
            let term = if max > order {
                t << DIST_WEIGHT_BITS
            } else {
                let cap = (DIST_SCORE_LOOKUP.len() - 1) as i32;
                DIST_SCORE_LOOKUP[t.min(cap) as usize] + (t - cap).max(0)
            };
            let score = term + i32::from(p.quantization.base_q_idx) - (area_log2(p.size) << 5);
            if ranked.iter().any(|r: &Rank| {
                r.score == score && r.order == p.order_hint && r.layer == p.header.mlayer_id()
            }) {
                continue;
            }
            ranked.push(Rank {
                slot: i as u8,
                distance: d,
                order: p.order_hint,
                score,
                q: p.quantization.base_q_idx,
                layer: p.header.mlayer_id(),
            });
        }
        if ranked.len() > usize::from(REFS_PER_FRAME)
            && let Some(drop) = unmapped(&ranked)
        {
            ranked[drop].score = i32::MAX;
        }
        ranked.sort_by_key(|r| r.score);
        let limit = usize::from(REFS_PER_FRAME.min(self.seq.reference_slots()));
        let mut indices = Vec::with_capacity(limit);
        indices.extend(ranked.iter().take(limit).map(|r| r.slot));
        if size.is_some() {
            for (i, p) in self.state.slots.iter().enumerate() {
                if indices.len() >= limit {
                    break;
                }
                if p.is_some_and(|p| p.order_hint == RESTRICTED_OH && self.eligible(i, &p)) {
                    indices.push(i as u8);
                }
            }
        }
        Some(indices)
    }

    // This cross-field check must happen while the parameters scope is
    // open, even if no prior pictures are available for a mid-stream join.
    pub(super) fn check_primary(&self, info: &Av2FrameInfo) -> Av2CodecResult<()> {
        let Some(primary) = info.parameters.as_ref().and_then(|p| p.primary_ref_frame) else {
            return Ok(());
        };
        if primary == PRIMARY_REF_NONE {
            return Ok(());
        }
        let Some(slots) = info.reference_slots() else {
            return Ok(());
        };
        let invalid = || Av2CodecError::invalid("primary_ref_frame", primary);
        let index = slots.get(usize::from(primary)).ok_or_else(invalid)?;
        if self
            .reference(*index, info)?
            .is_some_and(|p| p.order_hint == RESTRICTED_OH)
        {
            return Err(invalid());
        }
        Ok(())
    }

    pub(super) fn list(
        &self,
        info: &Av2FrameInfo,
        size: (u32, u32),
    ) -> Av2CodecResult<Option<FrameReferences>> {
        let Some(indices) = info.reference_slots() else {
            return Ok(None);
        };
        let mut pictures = Vec::with_capacity(indices.len());
        let mut distinct = 0u8;
        for (pos, &i) in indices.iter().enumerate() {
            let Some(p) = self.reference(i, info)? else {
                return Ok(None);
            };
            if !valid_size(size, p.size) {
                return Err(Av2CodecError::invalid("ref_frame_size", i));
            }
            if self.first_slot(usize::from(i), &p) {
                distinct |= 1 << pos;
            }
            pictures.push(p);
        }
        let Some(order_hint) = info.display_order_hint() else {
            return Ok(None);
        };
        let max_order_hint = self
            .state
            .slots
            .iter()
            .flatten()
            .map(|p| p.order_hint)
            .max()
            .unwrap_or_default();
        Ok(Some(FrameReferences {
            order_hint,
            max_order_hint,
            pictures,
            distinct,
            size,
            refresh: info.refresh_mask().unwrap_or_default(),
            slots: indices.to_vec(),
        }))
    }
}

struct Rank {
    slot: u8,
    distance: i32,
    order: i32,
    score: i32,
    q: u16,
    layer: u8,
}

fn unmapped(ranked: &[Rank]) -> Option<usize> {
    let min = ranked.iter().map(|r| r.q).min()?;
    let max = ranked.iter().map(|r| r.q).max()?;
    let threshold = (min + max).div_ceil(2);
    let mut sides = [(0u8, 0, 0); 2];
    for (i, r) in ranked.iter().enumerate() {
        if r.q < threshold || r.distance == 0 {
            continue;
        }
        let (count, furthest, index) = &mut sides[usize::from(r.distance < 0)];
        *count += 1;
        if r.distance.abs() > *furthest {
            *furthest = r.distance.abs();
            *index = i;
        }
    }
    let [past, future] = sides;
    let chosen = if (past.0, past.1) >= (future.0, future.1) {
        past
    } else {
        future
    };
    (chosen.0 != 0).then_some(chosen.2)
}

/// Only the current frame's selected references, in prediction order.
pub(super) struct FrameReferences {
    pub order_hint: i32,
    pub max_order_hint: i32,
    pub pictures: Vec<ReferencePicture>,
    distinct: u8,
    size: (u32, u32),
    refresh: u16,
    slots: Vec<u8>,
}

/// Positions in ref_frame_idx after §7.9.1, with the original §7.8 side test.
pub(super) struct TipPair {
    pub positions: [u8; 2],
    pub has_both_sides: bool,
}

impl FrameReferences {
    pub(super) fn valid_bru(&self, pos: u8) -> bool {
        let i = usize::from(pos);
        let p = &self.pictures[i];
        p.order_hint != RESTRICTED_OH
            && p.size == self.size
            && self.refresh & (1 << self.slots[i]) != 0
            && !self
                .pictures
                .iter()
                .enumerate()
                .any(|(j, r)| i != j && r.identity == p.identity)
    }

    pub(super) fn tip_pair(&self) -> Option<TipPair> {
        // §7.9.1 uses this exact swap order for ties. Restricted hints sort
        // last, and a co-located picture can sit between past and future.
        let hint = |i: u8| self.pictures[usize::from(i)].order_hint;
        let mut order: [u8; REFS_PER_FRAME as usize] = std::array::from_fn(|i| i as u8);
        let order = &mut order[..self.pictures.len()];
        for i in 0..order.len() {
            for j in i + 1..order.len() {
                if distance(hint(order[j]), hint(order[i])) < 0 {
                    order.swap(i, j);
                }
            }
        }
        let past = order.partition_point(|&i| distance(hint(i), self.order_hint) < 0);
        let first = past.checked_sub(1)?;
        let has_both_sides = order[past..]
            .iter()
            .any(|&i| hint(i) != RESTRICTED_OH && hint(i) > self.order_hint);
        let second = if has_both_sides {
            past
        } else {
            first.checked_sub(1)?
        };
        let positions = [order[first], order[second]];
        // §7.10.1 checks the chosen pair, without searching farther for a
        // replacement. A switch is eligible even though it is not INTER_FRAME.
        let pair = positions.map(|i| &self.pictures[usize::from(i)]);
        if pair.iter().any(|p| p.size != self.size)
            || !pair
                .iter()
                .any(|p| p.inter || matches!(p.header.obu_type, Kind::Switch | Kind::RasFrame))
        {
            return None;
        }
        Some(TipPair {
            positions,
            has_both_sides,
        })
    }

    pub(super) fn primary(&self, signalled: Option<u8>, q: u16) -> Option<u8> {
        if let Some(index) = signalled {
            return (index != PRIMARY_REF_NONE).then_some(index);
        }
        self.pictures
            .iter()
            .enumerate()
            .filter(|(i, p)| {
                p.inter && p.order_hint != RESTRICTED_OH && self.distinct & (1 << i) != 0
            })
            .min_by_key(|(_, p)| {
                (
                    p.quantization.base_q_idx.abs_diff(q),
                    distance(self.order_hint, p.order_hint).abs() - 2 * area_log2(p.size),
                    -p.order_hint,
                )
            })
            .map(|(i, _)| i as u8)
    }
}
