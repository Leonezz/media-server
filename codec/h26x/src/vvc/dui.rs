//! The first syntax element in D.5.1 does not depend on a buffering
//! period. Preserve its value and leave the remaining bits context-bound.
use super::{VvcSeiMessages, VvcSeiPayload, buffer_bytes, nesting::DECODING_UNIT_INFO};
use crate::{SeiData, SeiMessage, SeiPayload};
use std::ops::Range;
use wire_codec::{BitCursor, WireCodecError, WireCodecResult, WireSchema};

/// H.266 V4 D.5.1. Only the index is self-contained.
#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "decoding_unit_info", spec = media_standards::H266_V4, syntax = "Annex D.5.1", semantics = "Annex D.5.2")]
pub struct VvcDecodingUnitInfo {
    /// Zero-based index of a decoding unit in the current access unit.
    pub dui_decoding_unit_idx: u32,
}

impl VvcDecodingUnitInfo {
    pub(super) fn decode(c: &mut impl BitCursor) -> WireCodecResult<Self> {
        let dui_decoding_unit_idx = c.try_map_ue(Self::F.dui_decoding_unit_idx, |v| {
            u32::try_from(v).map_err(|_| WireCodecError::InvalidData("VVC DU index out of range"))
        })?;
        Ok(Self {
            dui_decoding_unit_idx,
        })
    }
}

// Only store extra records beyond the optional detail budget. Even if
// the bounded payload is malformed its missing index must not disappear.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Record {
    size: u32,
    offset: u32,
    info: Option<VvcDecodingUnitInfo>,
}

impl Record {
    fn direct(header: SeiPayload, offset: u32, data: &SeiData<VvcSeiPayload>) -> Option<Self> {
        let info = match data {
            SeiData::Codec(VvcSeiPayload::DecodingUnitInfo(info)) => Some(*info),
            SeiData::Codec(VvcSeiPayload::Invalid(_)) if header.kind == DECODING_UNIT_INFO => None,
            // In a suffix NAL, payload type 130 is reserved_message().
            _ => return None,
        };
        Some(Self {
            size: header.size,
            offset,
            info,
        })
    }

    pub(super) fn payload(self) -> WireCodecResult<(SeiPayload, u32, VvcDecodingUnitInfo)> {
        let info = self
            .info
            .ok_or(WireCodecError::InvalidData("missing VVC DU index"))?;
        Ok((
            SeiPayload {
                kind: DECODING_UNIT_INFO,
                size: self.size,
            },
            self.offset,
            info,
        ))
    }
}

pub(super) fn records<'a>(
    kept: &'a [SeiMessage<VvcSeiPayload>],
    omitted: &'a [Record],
) -> impl Iterator<Item = Record> + 'a {
    kept.iter()
        .filter_map(|m| Record::direct(m.header, m.rbsp_offset, &m.data))
        .chain(omitted.iter().copied())
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Index {
    count: usize,
    pub omitted: Vec<Record>,
}

impl Index {
    // Every DUI has at least one target. Bound even omitted direct DUIs
    // by the AU association budget, independently of the PU copy limit.
    pub(super) fn record(
        &mut self,
        header: SeiPayload,
        offset: u32,
        data: &SeiData<VvcSeiPayload>,
        omitted: bool,
    ) -> Range<u32> {
        let first = self.omitted.len() as u32;
        if let Some(record) = Record::direct(header, offset, data) {
            self.count += 1;
            if omitted && self.count <= VvcSeiMessages::MAX_LAYER_TARGETS {
                self.omitted.push(record);
            }
        } else if let SeiData::Codec(VvcSeiPayload::ScalableNesting(sn)) = data {
            let inner = &sn.nested;
            self.count += inner.duis.count;
            if omitted && inner.duis.count != 0 && self.count <= VvcSeiMessages::MAX_LAYER_TARGETS {
                self.omitted
                    .extend(records(&inner.messages, &inner.duis.omitted));
            }
        }
        first..self.omitted.len() as u32
    }

    pub(super) fn check_budget(&self) -> WireCodecResult<()> {
        if self.count > VvcSeiMessages::MAX_LAYER_TARGETS {
            return Err(WireCodecError::LengthOverflow {
                value: self.count,
                max: VvcSeiMessages::MAX_LAYER_TARGETS,
            });
        }
        Ok(())
    }

    pub(super) fn heap_bytes(&self) -> usize {
        buffer_bytes(&self.omitted)
    }
}
