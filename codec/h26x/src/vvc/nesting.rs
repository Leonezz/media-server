//! H.266 V4 D.6. Nested sei_message() records remain in the containing
//! RBSP's coordinate space. They have no independent rbsp_trailing_bits().

use std::ops::Range;

use wire_codec::{
    BitCursor, BitRead, FieldSpec, RbspByteCursor, SyntaxValue, WireCodecError, WireCodecResult,
    WireSchema,
};

use super::{ReadState, VvcSei, VvcSeiMessages, buffer_bytes};
use crate::{Sei, SeiPayload, SeiReader, extended_value};

pub(super) const SCALABLE_NESTING: u32 = 133;
pub(super) const DECODED_PICTURE_HASH: u32 = 132;
pub(super) const BUFFERING_PERIOD: u32 = 0;
pub(super) const PICTURE_TIMING: u32 = 1;
pub(super) const DECODING_UNIT_INFO: u32 = 130;
pub(super) const SUBPICTURE_LEVEL_INFO: u32 = 203;
pub(super) const MAX_LAYER_ID: u8 = 55; // §7.4.2.2
pub(super) const MAX_OLSS: usize = 257; // vps_num_output_layer_sets_minus2 is u(8), Eq. (31)
const MAX_SUBPICTURE_ID_BITS: usize = 16;
const MAX_NESTED_MESSAGES: usize = 64;

pub(super) fn check_ols_count(required: u16, total: usize) -> WireCodecResult<()> {
    if required != 0 && !(usize::from(required)..=MAX_OLSS).contains(&total) {
        return Err(WireCodecError::InvalidData(
            "scalable nesting OLS outside active VPS",
        ));
    }
    Ok(())
}

pub(super) fn check_layer(layer: u8) -> WireCodecResult<()> {
    if layer > MAX_LAYER_ID {
        return Err(WireCodecError::InvalidData("reserved VVC SEI layer id"));
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Targets {
    Olss(OutputLayerSets),
    AllLayers,
    Layers(ExplicitLayers),
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "nesting_olss", spec = media_standards::H266_V4, syntax = "Annex D.6.1", semantics = "Annex D.6.2")]
#[wire_transient(
    sn_num_olss_minus1,
    domain = Numeric,
    doc = "Number of explicitly targeted output layer sets minus one."
)]
#[wire_computed(
    nesting_ols_idx,
    domain = Identifier,
    doc = "Absolute output layer set index derived by Equation (1635)."
)]
struct OutputLayerSets {
    /// The first coded delta is absolute. Later deltas omit the mandatory increment.
    #[wire(domain = Numeric, rename = "sn_ols_idx_delta_minus1")]
    indices: Vec<u16>,
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "nesting_layers", spec = media_standards::H266_V4, syntax = "Annex D.6.1", semantics = "Annex D.6.2")]
#[wire_transient(
    sn_num_layers_minus1,
    domain = Numeric,
    doc = "Number of additional layers after the implicit SEI NAL layer."
)]
struct ExplicitLayers {
    /// Explicit layer identifiers starting at index one. Index zero is nuh_layer_id.
    #[wire(domain = Identifier)]
    sn_layer_id: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "nesting_subpictures", spec = media_standards::H266_V4, syntax = "Annex D.6.1", semantics = "Annex D.6.2")]
#[wire_transient(
    sn_num_subpics_minus1,
    domain = Numeric,
    doc = "Number of selected subpictures minus one."
)]
struct Subpictures {
    /// Width of the following subpicture identifiers minus one.
    #[wire(domain = Numeric, unit = "bits")]
    sn_subpic_id_len_minus1: u8,
    /// Subpicture identifier, distinct from a subpicture index.
    #[wire(domain = Identifier)]
    sn_subpic_id: Vec<u16>,
}

/// Scoping and complete child messages of one scalable_nesting() payload.
/// All child offsets are relative to the containing SEI NAL's unescaped body.
#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "scalable_nesting", spec = media_standards::H266_V4, syntax = "Annex D.6.1", semantics = "Annex D.6.2",
    reference(spec = media_standards::H266_V4, clause = "Annex D.2.2", role = constraint))]
#[wire_transient(
    sn_ols_flag,
    domain = Flag,
    doc = "Targets output layer sets instead of individual layers."
)]
#[wire_transient(
    sn_subpic_flag,
    domain = Flag,
    doc = "Explicit subpicture identifiers follow the layer selection."
)]
#[wire_transient(
    sn_all_layers_flag,
    domain = Flag,
    doc = "Selects the SEI NAL layer and all higher layers."
)]
#[wire_transient(
    sn_num_seis_minus1,
    domain = Numeric,
    doc = "Number of directly contained SEI messages minus one."
)]
#[wire_transient(sn_zero_bit, domain = Reserved, doc = "Zero padding before the first nested SEI message.")]
#[wire_scope(ols, doc = "A targeted output layer set.")]
#[wire_scope(layer, doc = "An additional explicitly signalled layer.")]
#[wire_scope(subpicture, doc = "One targeted subpicture identifier.")]
#[wire_scope(alignment, doc = "One alignment bit before the message list.")]
pub struct VvcScalableNesting {
    #[wire(skip)]
    targets: Targets,
    #[wire(skip)]
    subpictures: Option<Subpictures>,
    /// Child syntax with independent hash declarations. Nested scalable
    /// nesting messages are forbidden by H.266 D.2.2.
    #[wire(skip)]
    pub nested: VvcSeiMessages,
    /// Includes the child type and size octets, excludes the wrapper's extension.
    #[wire(skip)]
    records: Range<u32>,
}

fn bounded_ue(c: &mut impl BitCursor, field: FieldSpec, max: usize) -> WireCodecResult<usize> {
    c.try_map_ue(field, |v| {
        (v <= max as u64)
            .then_some(v as usize)
            .ok_or(WireCodecError::InvalidData(
                "VVC scalable nesting value out of range",
            ))
    })
}

impl VvcScalableNesting {
    /// Absolute OLS indices, or None for layer-based targeting.
    pub fn ols_indices(&self) -> Option<&[u16]> {
        match &self.targets {
            Targets::Olss(olss) => Some(&olss.indices),
            _ => None,
        }
    }

    /// Test the target by its VPS output layer set index.
    pub fn applies_to_ols(&self, target_ols_idx: usize) -> bool {
        self.ols_indices().is_some_and(|ids| {
            ids.binary_search_by_key(&target_ols_idx, |&id| usize::from(id))
                .is_ok()
        })
    }

    /// Check the context-dependent bounds in D.6.2 against the active VPS.
    pub fn validate_ols_count(&self, total_num_olss: usize) -> WireCodecResult<()> {
        check_ols_count(self.required_olss(), total_num_olss)
    }

    pub(super) fn required_olss(&self) -> u16 {
        // The first delta is bounded by TotalNumOlss - 2. Strictly increasing
        // indices make the last index cover all later deltas and the count.
        self.ols_indices()
            .map_or(0, |ids| (ids[0] + 2).max(ids[ids.len() - 1] + 1))
    }

    pub(super) fn record_range(&self) -> Range<usize> {
        self.records.start as usize..self.records.end as usize
    }

    /// Explicit additional layers. An empty slice selects only the NAL layer.
    pub fn additional_layer_ids(&self) -> Option<&[u8]> {
        match &self.targets {
            Targets::Layers(layers) => Some(&layers.sn_layer_id),
            _ => None,
        }
    }

    pub fn all_layers(&self) -> bool {
        matches!(self.targets, Targets::AllLayers)
    }

    /// Tests a layer-based selection. An OLS selection must be matched by OLS
    /// index, since an individual layer can occur in multiple output layer sets.
    pub fn applies_to_layer(&self, nal_layer_id: u8, target_layer_id: u8) -> bool {
        if target_layer_id > MAX_LAYER_ID || target_layer_id < nal_layer_id {
            return false;
        }
        match &self.targets {
            Targets::Olss(_) => false,
            Targets::AllLayers => true,
            Targets::Layers(layers) => {
                target_layer_id == nal_layer_id || layers.sn_layer_id.contains(&target_layer_id)
            }
        }
    }

    pub fn subpicture_ids(&self) -> Option<&[u16]> {
        self.subpictures.as_ref().map(|s| s.sn_subpic_id.as_slice())
    }

    pub fn subpicture_id_bits(&self) -> Option<u8> {
        self.subpictures
            .as_ref()
            .map(|s| s.sn_subpic_id_len_minus1 + 1)
    }

    /// Pass a SubpicIdVal for a multi-subpicture layer. None denotes a layer
    /// containing just one subpicture, which D.6.2 includes implicitly.
    pub fn applies_to_subpicture(&self, id: Option<u16>) -> bool {
        match (self.subpicture_ids(), id) {
            (Some(ids), Some(id)) => ids.contains(&id),
            _ => true,
        }
    }

    pub(super) fn retained_heap_bytes(&self) -> usize {
        let target = match &self.targets {
            Targets::AllLayers => 0,
            Targets::Layers(layers) => buffer_bytes(&layers.sn_layer_id),
            Targets::Olss(olss) => buffer_bytes(&olss.indices),
        };
        target
            + self
                .subpictures
                .as_ref()
                .map_or(0, |s| buffer_bytes(&s.sn_subpic_id))
            + self.nested.retained_heap_bytes()
    }

    fn header(
        c: &mut impl BitCursor,
        nal_layer_id: Option<u8>,
    ) -> WireCodecResult<(Targets, Option<Subpictures>, usize)> {
        let f = Self::F;
        let ols = c.bit(f.sn_ols_flag)?;
        let subpic = c.bit(f.sn_subpic_flag)?;
        let targets = if ols {
            let o = OutputLayerSets::F;
            let count = bounded_ue(c, o.sn_num_olss_minus1, MAX_OLSS - 1)? + 1;
            let mut indices = Vec::with_capacity(count);
            let mut base = 0;
            for i in 0..count {
                let index = c.scope_indexed(f.ols, i as u32, |c| -> WireCodecResult<_> {
                    let index = c.try_map_ue(o.indices, |delta| {
                        if delta > (MAX_OLSS - 2) as u64 || base + delta >= MAX_OLSS as u64 {
                            return Err(WireCodecError::InvalidData(
                                "VVC nesting OLS index out of range",
                            ));
                        }
                        Ok((base + delta) as u16)
                    })?;
                    c.computed(o.nesting_ols_idx, || {
                        (SyntaxValue::UInt(index.into()), None)
                    });
                    Ok(index)
                })?;
                base = u64::from(index) + 1;
                indices.push(index);
            }
            Targets::Olss(OutputLayerSets { indices })
        } else if c.bit(f.sn_all_layers_flag)? {
            Targets::AllLayers
        } else {
            let l = ExplicitLayers::F;
            let implicit = nal_layer_id.unwrap_or(0);
            let count = bounded_ue(
                c,
                l.sn_num_layers_minus1,
                usize::from(MAX_LAYER_ID - implicit),
            )?;
            let mut sn_layer_id = Vec::with_capacity(count);
            for i in 1..=count {
                let id = c.scope_indexed(f.layer, i as u32, |c| {
                    c.try_map_bits(l.sn_layer_id, 6, |value| {
                        let id = value as u8;
                        check_layer(id)?;
                        (id > implicit)
                            .then_some(id)
                            .ok_or(WireCodecError::InvalidData(
                                "explicit nesting layer must be greater than nuh_layer_id",
                            ))
                    })
                })?;
                sn_layer_id.push(id);
            }
            Targets::Layers(ExplicitLayers { sn_layer_id })
        };
        let subpictures = if subpic {
            let s = Subpictures::F;
            let count = bounded_ue(c, s.sn_num_subpics_minus1, super::MAX_SUBPICTURES - 1)? + 1;
            let width = bounded_ue(c, s.sn_subpic_id_len_minus1, MAX_SUBPICTURE_ID_BITS - 1)? as u8;
            let mut sn_subpic_id = Vec::with_capacity(count);
            for i in 0..count {
                sn_subpic_id.push(c.scope_indexed(f.subpicture, i as u32, |c| {
                    c.u16_bits(s.sn_subpic_id, u32::from(width) + 1)
                })?);
            }
            Some(Subpictures {
                sn_subpic_id_len_minus1: width,
                sn_subpic_id,
            })
        } else {
            None
        };
        let count = bounded_ue(c, f.sn_num_seis_minus1, MAX_NESTED_MESSAGES - 1)? + 1;
        let mut i = 0;
        while !c.is_byte_aligned() {
            c.scope_indexed(f.alignment, i, |c| {
                c.try_map_bit(f.sn_zero_bit, |bit| {
                    (!bit).then_some(()).ok_or(WireCodecError::InvalidData(
                        "nonzero VVC scalable nesting alignment bit",
                    ))
                })
            })?;
            i += 1;
        }
        Ok((targets, subpictures, count))
    }

    pub(super) fn prefix_count(c: &mut impl BitCursor) -> WireCodecResult<usize> {
        Self::header(c, None).map(|(_, _, count)| count)
    }

    pub(super) fn decode(
        c: &mut SeiReader<'_>,
        placement: VvcSei,
        nal_layer_id: Option<u8>,
        timing: Option<super::Lookup<'_>>,
    ) -> WireCodecResult<Self> {
        let (targets, subpictures, count) = Self::header(c, nal_layer_id)?;
        let start = c.logical_bits_read() / 8;
        let mut nested = VvcSeiMessages::default();
        let mut state = ReadState::new(timing);
        let rules = NestingRules {
            placement,
            ols: matches!(targets, Targets::Olss(_)),
            subpic: subpictures.is_some(),
        };
        for index in 0..count {
            let mut complete = false;
            let result = c.scope_indexed(Sei::<()>::F.messages, index as u32, |c| {
                let kind = extended_value(c, SeiPayload::F.kind, &[], Some(placement))?;
                rules
                    .accept(kind, &nested)
                    .map_err(|err| c.field_error(SeiPayload::F.kind, err))?;
                let size = extended_value(c, SeiPayload::F.size, &[], None)?;
                let before = c.logical_bits_read();
                let result = c.with_rbsp_bytes(size as usize, |c| {
                    c.scope(Sei::<()>::F.payload, |c| {
                        nested.read_message(
                            c,
                            placement,
                            nal_layer_id,
                            SeiPayload { kind, size },
                            &mut state,
                        )
                    })
                });
                complete = c.is_byte_aligned() && (c.logical_bits_read() - before) / 8 == size;
                result
            });
            // A failed optional child is still a complete sei_message() if its
            // declared end was reached. Its diagnostic and Invalid value survive.
            if !complete {
                result?;
                return Err(WireCodecError::InvalidData("incomplete nested SEI payload"));
            }
        }
        Ok(Self {
            targets,
            subpictures,
            nested,
            records: start..c.logical_bits_read() / 8,
        })
    }
}

// H.266 D.2.2 and D.6.2 apply before interpreting the child's payload.
// In particular, a forbidden recursive type never enters the decoder.
struct NestingRules {
    placement: VvcSei,
    ols: bool,
    subpic: bool,
}

/// D.2.2 also constrains siblings outside an individual wrapper. Direct
/// timing can only accompany other direct timing, and filler only other
/// filler. Preserve the first offending message past the detail budget.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Contents {
    #[default]
    Empty,
    DirectTiming,
    Manifest,
    Indications,
    Filler,
    Ordinary,
    NestedOther,
    NestedTiming,
    Conflict {
        index: u32,
        kind: u32,
    },
}

impl Contents {
    pub(super) fn observe(
        &mut self,
        next: Self,
        index: u32,
        kind: u32,
        ordered: bool,
    ) -> WireCodecResult<()> {
        use Contents::*;
        *self = match (*self, next) {
            (Conflict { .. }, _) => return Ok(()),
            // Direct timing applies to a common set of OLSs. Wrapper
            // ordering, in contrast, depends on their actual targets.
            _ if !ordered => Conflict { index, kind },
            (Empty, new) => new,
            (Manifest, Manifest) => Conflict { index, kind },
            (Manifest, Indications) => Indications,
            (a, b) if a == b => a,
            (Ordinary, NestedOther) | (NestedOther, Ordinary) => NestedOther,
            _ => Conflict { index, kind },
        };
        if matches!(self, Conflict { .. }) {
            return Err(Self::error());
        }
        Ok(())
    }

    pub(super) fn error() -> WireCodecError {
        WireCodecError::InvalidData("incompatible messages in one VVC SEI NAL unit")
    }
}

/// H.266 D.2.2 ordering evidence for timing messages in one OLS.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Timing {
    bp: bool,
    pub(super) pt: bool,
    pub(super) dui: bool,
    sli: bool,
}

impl Timing {
    /// True even when a bounded BP payload was locally malformed.
    pub fn has_buffering_period(self) -> bool {
        self.bp
    }

    /// Common picture timing applies to every OLS, even across layers.
    pub fn has_picture_timing(self) -> bool {
        self.pt
    }

    /// Merge a later group for this OLS only if its ordering is permitted.
    pub fn append(&mut self, next: Self) -> WireCodecResult<()> {
        if !self.can_precede(next) {
            return Err(WireCodecError::InvalidData(
                "out-of-order timing messages for one OLS",
            ));
        }
        self.merge(next);
        Ok(())
    }

    pub(super) fn for_kind(kind: u32) -> Self {
        Self {
            bp: kind == BUFFERING_PERIOD,
            pt: kind == PICTURE_TIMING,
            dui: kind == DECODING_UNIT_INFO,
            sli: kind == SUBPICTURE_LEVEL_INFO,
        }
    }

    /// Combine evidence from disjoint scopes without imposing an order.
    pub fn merge(&mut self, next: Self) {
        self.bp |= next.bp;
        self.pt |= next.pt;
        self.dui |= next.dui;
        self.sli |= next.sli;
    }

    pub(super) fn any(self) -> bool {
        self != Self::default()
    }

    pub(super) fn has_other_than_pt(self) -> bool {
        self.bp || self.dui || self.sli
    }

    pub(super) fn remove_on_reduction(self, same_pic_timing: bool) -> bool {
        self.has_other_than_pt() || (self.pt && !same_pic_timing)
    }

    // All children in the same wrapper apply to the same OLSs. D.2.2
    // constrains these pairs even before the rest of the AU is available.
    pub(super) fn can_precede(self, next: Self) -> bool {
        !(self.bp && next.sli || (self.pt || self.dui) && next.bp || self.dui && next.pt)
    }
}

pub(super) fn vcl_associated(kind: u32) -> bool {
    matches!(kind, 3 | 19 | 45 | 47 | 56 | 129 | DECODED_PICTURE_HASH | 137 | 142 | 144 | 145
        | 147..=150 | 153..=156 | 165 | 168 | 177 | 179 | 180 | 200..=202 | 204..=227)
}

impl NestingRules {
    fn accept(&self, kind: u32, previous: &VvcSeiMessages) -> WireCodecResult<()> {
        let current = Timing::for_kind(kind);
        let timing = current.any();
        let reason = match kind {
            3 | SCALABLE_NESTING | 179 | 180 | 208 => "forbidden scalable-nested SEI type",
            DECODED_PICTURE_HASH if self.placement != VvcSei::Suffix => {
                "nested hash requires suffix SEI"
            }
            DECODED_PICTURE_HASH if !self.subpic => "nested hash requires subpicture targets",
            _ if self.placement == VvcSei::Suffix && kind != DECODED_PICTURE_HASH => {
                "only hashes may be nested in suffix SEI"
            }
            222..=224 => "suffix-only SEI in prefix scalable nesting",
            SUBPICTURE_LEVEL_INFO if self.subpic => "SLI cannot target specific subpictures",
            _ if timing && !self.ols => "nested timing or SLI requires OLS targets",
            _ if self.ols && vcl_associated(kind) => {
                "VCL-associated nested SEI requires layer targets"
            }
            _ if !previous.messages.is_empty() && previous.has_ols_timing() != timing => {
                "mixed timing and other nested SEI messages"
            }
            _ if !previous.timing_codes().can_precede(current) => {
                "out-of-order nested timing SEI messages"
            }
            _ => return Ok(()),
        };
        Err(WireCodecError::InvalidData(reason))
    }
}
