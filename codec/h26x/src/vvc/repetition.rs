//! H.266 V4 D.3.1. Index the complete sei_payload() syntax, including
//! extension bits. A PU can span several NAL units of either SEI kind.

use super::{VvcSeiMessages, VvcSeiPayload};
use crate::{SeiData, SeiPayload};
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

// D.6.1 calls sei_message() for the children. D.3.1 counts the outer 133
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

    /// Number of PicUnitRepConSeiList payloads, including nested messages.
    pub fn pu_payload_count(&self) -> usize {
        self.pu_payload_count
    }

    /// D.3.1 payload headers and logical byte offsets in this NAL's RBSP.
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
        // The only container, scalable nesting (133), is itself in the list.
        if !constrained(header.kind) {
            return;
        }
        self.pu_payload_count += 1 + nested(data).map_or(0, Self::pu_payload_count);
        if omitted && self.pu_payload_count <= Self::MAX_PU_PAYLOADS {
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
        Ok(())
    }
}
