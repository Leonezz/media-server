//! H.266 V4 D.2.2. Index the complete sei_payload() syntax, including
//! extension bits. A PU can span several NAL units of either SEI kind.

use super::{VvcScalableNesting, VvcSeiMessages, VvcSeiPayload, buffer_bytes, nesting};
use crate::{SeiData, SeiPayload};
use std::ops::Range;
use wire_codec::{WireCodecError, WireCodecResult};

// PicUnitRepConSeiList. In particular 130 is subject to a DU limit, not
// this PU limit. Neither placement nor a message's persistence changes it.
fn constrained(kind: u32) -> bool {
    matches!(kind, 0 | 1 | 19 | 45 | 47 | 56 | 129 | 132 | 133 | 137 | 142 | 144 | 145
        | 147..=150 | 153..=156 | 165 | 168 | 177 | 179 | 180 | 200..=227)
}

fn nested(data: &SeiData<VvcSeiPayload>) -> Option<&VvcSeiMessages> {
    match data {
        SeiData::Codec(VvcSeiPayload::ScalableNesting(sn)) => Some(&sn.nested),
        _ => None,
    }
}

// D.6.1 calls sei_message() for the children. D.2.2 counts the outer 133
// and each constrained child. Recursive scalable nesting is forbidden.
fn records(
    header: SeiPayload,
    offset: u32,
    data: &SeiData<VvcSeiPayload>,
) -> impl Iterator<Item = (SeiPayload, u32)> + '_ {
    constrained(header.kind)
        .then_some((header, offset))
        .into_iter()
        .chain(nested(data).into_iter().flat_map(|inner| {
            inner
                .messages
                .iter()
                .filter(|m| constrained(m.header.kind))
                .map(|m| (m.header, m.rbsp_offset))
                .chain(inner.omitted_pu_payloads.iter().copied())
        }))
}

impl VvcSeiMessages {
    /// Implementation budget for PU repetition checks, independent of
    /// the Wire tree and optional details. At most 384 KiB of extra ranges
    /// per NAL, including children of omitted scalable nesting messages.
    pub const MAX_PU_PAYLOADS: usize = 32 * 1024;

    /// Bound explicit subpicture IDs in one NAL and expanded layer /
    /// subpicture associations in one AU, independently of detail retention.
    pub const MAX_LAYER_TARGETS: usize = 64 * 1024;

    /// Number of PicUnitRepConSeiList payloads, including nested messages.
    pub fn pu_payload_count(&self) -> usize {
        self.pu_payload_count
    }

    /// D.2.2 payload headers and logical byte offsets in this NAL's RBSP.
    /// The offset addresses the first byte after the payload size field.
    pub fn pu_payloads(&self) -> impl Iterator<Item = (SeiPayload, u32)> + '_ {
        self.messages
            .iter()
            .flat_map(|m| records(m.header, m.rbsp_offset, &m.data))
            .chain(self.omitted_pu_payloads.iter().copied())
    }

    pub(super) fn record_pu_payloads(
        &mut self,
        header: SeiPayload,
        offset: u32,
        data: &SeiData<VvcSeiPayload>,
        omitted: bool,
    ) {
        // H.274 §8.2.2: all bytes are ff_byte. Filler has no PU limit.
        if matches!(data, SeiData::Codec(VvcSeiPayload::Filler)) {
            if let Some((first, _)) = self.fillers[0] {
                if first.size != header.size {
                    self.fillers[1].get_or_insert((header, offset));
                }
            } else {
                self.fillers[0] = Some((header, offset));
            }
        }
        // The only container, scalable nesting (133), is itself in the list.
        if !constrained(header.kind) {
            return;
        }
        self.pu_payload_count += 1 + nested(data).map_or(0, Self::pu_payload_count);
        if self.pu_payload_count > Self::MAX_PU_PAYLOADS {
            return;
        }
        if let SeiData::Codec(VvcSeiPayload::ScalableNesting(sn)) = data
            && sn.nested.pu_payloads().any(|(h, _)| layer_content(h.kind))
        {
            self.targeted_ids += sn.subpicture_ids().map_or(0, <[u16]>::len);
            if omitted && self.targeted_ids <= Self::MAX_LAYER_TARGETS {
                self.omitted_targets
                    .get_or_insert_with(Default::default)
                    .push(sn);
            }
        }
        if omitted {
            for entry in records(header, offset, data) {
                self.omitted_pu_payloads.push(entry);
            }
        }
    }

    pub(super) fn check_pu_payload_budget(&self) -> WireCodecResult<()> {
        if self.pu_payload_count > Self::MAX_PU_PAYLOADS {
            return Err(WireCodecError::LengthOverflow {
                value: self.pu_payload_count,
                max: Self::MAX_PU_PAYLOADS,
            });
        }
        if self.targeted_ids > Self::MAX_LAYER_TARGETS {
            return Err(WireCodecError::LengthOverflow {
                value: self.targeted_ids,
                max: Self::MAX_LAYER_TARGETS,
            });
        }
        Ok(())
    }
}

// D.2.2 compares layer-targeted content within an AU, independently of
// the PU repetition limit. 211 has a separate rule keyed by nnpfa_target_id.
// OLS timing and DU messages need different association information.
fn layer_content(kind: u32) -> bool {
    nesting::vcl_associated(kind)
        && !matches!(kind, 132 | 142 | 201 | 210 | 211 | 213 | 214 | 219..=224)
}

// Additional target layers only. D.6.2 also includes the NAL layer itself.
fn additional(sn: &VvcScalableNesting) -> u64 {
    if sn.all_layers() {
        u64::MAX
    } else {
        sn.additional_layer_ids()
            .unwrap_or_default()
            .iter()
            .fold(0, |mask, id| mask | (1u64 << id))
    }
}

// Retained wrappers already own the target lists. For omitted wrappers,
// index only nontrivial selections, once per wrapper rather than per child.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Selection {
    children: Range<u32>,
    additional: u64,
    ids: Range<u32>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Selections {
    ranges: Vec<Selection>,
    subpics: Vec<u16>,
}

impl Selections {
    fn push(&mut self, sn: &VvcScalableNesting) {
        let additional = additional(sn);
        let ids = sn.subpicture_ids().unwrap_or_default();
        if additional == 0 && ids.is_empty() {
            return;
        }
        let start = self.subpics.len();
        let end = start + ids.len();
        let children = sn.record_range();
        self.ranges.push(Selection {
            children: children.start as u32..children.end as u32,
            additional,
            ids: start as u32..end as u32,
        });
        self.subpics.extend_from_slice(ids);
    }

    pub(super) fn heap_bytes(&self) -> usize {
        size_of::<Self>() + buffer_bytes(&self.ranges) + buffer_bytes(&self.subpics)
    }
}

impl VvcSeiMessages {
    /// D.2.2 layer-associated payloads subject to content equality. The
    /// tuple gives the header, logical RBSP byte offset, candidate layer
    /// mask (intersect with the active layers), and targeted subpicture IDs.
    /// An empty ID list covers the layer. D.6.2 makes every list cover a
    /// layer with only one subpicture. Valid filler is summarized by up to
    /// two distinct sizes since every payload byte is 0xff.
    pub fn layer_payloads(
        &self,
        nal_layer_id: u8,
    ) -> impl Iterator<Item = (SeiPayload, u32, u64, &[u16])> + '_ {
        let base = 1u64.checked_shl(nal_layer_id.into()).unwrap_or_default();
        let layers = move |more: u64| {
            if more == u64::MAX {
                more.checked_shl(nal_layer_id.into()).unwrap_or_default()
            } else {
                base | more
            }
        };
        let retained = self.messages.iter().flat_map(move |m| {
            let (mask, ids) = match &m.data {
                SeiData::Codec(VvcSeiPayload::ScalableNesting(sn)) => (
                    layers(additional(sn)),
                    sn.subpicture_ids().unwrap_or_default(),
                ),
                _ => (base, &[][..]),
            };
            records(m.header, m.rbsp_offset, &m.data)
                .filter(|(header, _)| layer_content(header.kind))
                .map(move |(header, offset)| (header, offset, mask, ids))
        });
        let mut selections = self
            .omitted_targets
            .iter()
            .flat_map(|targets| targets.ranges.iter().map(|s| (s, &targets.subpics)))
            .peekable();
        let omitted = self
            .omitted_pu_payloads
            .iter()
            .filter(|(header, _)| layer_content(header.kind))
            .map(move |&(header, offset)| {
                while selections
                    .peek()
                    .is_some_and(|(s, _)| s.children.end <= offset)
                {
                    selections.next();
                }
                if let Some(&(s, all)) = selections
                    .peek()
                    .filter(|(s, _)| s.children.contains(&offset))
                {
                    let ids = &all[s.ids.start as usize..s.ids.end as usize];
                    (header, offset, layers(s.additional), ids)
                } else {
                    (header, offset, base, &[][..])
                }
            });
        let fillers = self
            .fillers
            .iter()
            .flatten()
            .map(move |&(header, offset)| (header, offset, base, &[][..]));
        retained.chain(omitted).chain(fillers)
    }
}
