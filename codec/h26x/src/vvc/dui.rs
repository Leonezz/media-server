//! H.266 V4 D.5. Decode the self-contained index before resolving the
//! BP for the targeted operation points. Do not read it again at AU close.

use super::{
    MAX_SUBLAYERS, VvcBufferingPeriod, VvcSeiMessages, VvcSeiPayload, buffer_bytes,
    nesting::DECODING_UNIT_INFO,
};
use crate::{SeiData, SeiMessage, SeiPayload, SeiReader};
use std::ops::Range;
use wire_codec::{BitCursor, BitRead, MsbBitReader, WireCodecError, WireCodecResult, WireSchema};

/// Only BP fields that select the DUI grammar. Widths carried entirely by
/// the PT must not introduce a false layout conflict here.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct VvcDecodingUnitLayout {
    max: u8,
    cpb: Option<u8>,
    dpb: Option<u8>,
}

impl VvcDecodingUnitLayout {
    /// None means this BP does not select a DUI, as distinct from not
    /// knowing the applicable BP at all.
    pub fn from_buffering_period(bp: &VvcBufferingPeriod) -> WireCodecResult<Option<Self>> {
        let Some(du) = bp.du_hrd else { return Ok(None) };
        if du.bp_du_cpb_params_in_pic_timing_sei_flag && du.bp_du_dpb_params_in_pic_timing_sei_flag
        {
            return Ok(None);
        }
        const INVALID: WireCodecError = WireCodecError::InvalidData("invalid VVC DUI layout");
        let max = bp.bp_max_sublayers_minus1;
        if usize::from(max) >= MAX_SUBLAYERS {
            return Err(INVALID);
        }
        let width = |v: u8| (v < 32).then(|| v + 1).ok_or(INVALID);
        Ok(Some(Self {
            max,
            cpb: (!du.bp_du_cpb_params_in_pic_timing_sei_flag)
                .then(|| width(du.bp_du_cpb_removal_delay_increment_length_minus1))
                .transpose()?,
            dpb: (!du.bp_du_dpb_params_in_pic_timing_sei_flag)
                .then(|| width(du.bp_dpb_output_delay_du_length_minus1))
                .transpose()?,
        }))
    }
}

/// Conditional part of decoding_unit_info(). Only signalled fields
/// occupy wire ranges, even when a missing value can be inferred.
#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "dui_delays", spec = media_standards::H266_V4, syntax = "Annex D.5.1", semantics = "Annex D.5.2")]
#[wire_scope(sublayer, doc = "Delay signalling for this temporal sublayer.")]
#[wire_transient(
    dui_sublayer_delays_present_flag,
    domain = Flag,
    doc = "An increment for this lower sublayer follows."
)]
#[wire_transient(
    dui_dpb_output_du_delay_present_flag,
    domain = Flag,
    doc = "This DUI carries the AU output delay."
)]
pub struct VvcDecodingUnitDelays {
    /// Explicit increments by TemporalId, in clock sub-ticks.
    #[wire(domain = Numeric)]
    pub dui_du_cpb_removal_delay_increment: [Option<u32>; MAX_SUBLAYERS],
    /// Explicit output delay in clock sub-ticks.
    #[wire(domain = Numeric)]
    pub dui_dpb_output_du_delay: Option<u32>,
}

impl VvcDecodingUnitDelays {
    /// D.5.2 infers a missing lower value from the highest sublayer,
    /// even when an intermediate sublayer has its own explicit value.
    pub fn removal_delay_increment(&self, temporal_id: u8) -> Option<u32> {
        let rows = self
            .dui_du_cpb_removal_delay_increment
            .get(usize::from(temporal_id)..)?;
        rows.first()
            .copied()
            .flatten()
            .or_else(|| rows.iter().rev().flatten().copied().next())
    }

    fn decode(
        c: &mut impl BitCursor,
        layout: VvcDecodingUnitLayout,
        temporal_id: u8,
    ) -> WireCodecResult<Self> {
        let f = Self::F;
        if usize::from(temporal_id) >= MAX_SUBLAYERS {
            return Err(WireCodecError::InvalidData("invalid VVC DUI TemporalId"));
        }
        let mut delays = [None; MAX_SUBLAYERS];
        if let Some(width) = layout.cpb {
            for i in temporal_id..=layout.max {
                delays[usize::from(i)] = c.scope_indexed(f.sublayer, i.into(), |c| {
                    let present = i == layout.max || c.bit(f.dui_sublayer_delays_present_flag)?;
                    present
                        .then(|| c.u32_bits(f.dui_du_cpb_removal_delay_increment, width.into()))
                        .transpose()
                })?;
            }
        }
        let output = if let Some(width) = layout.dpb
            && c.bit(f.dui_dpb_output_du_delay_present_flag)?
        {
            Some(c.u32_bits(f.dui_dpb_output_du_delay, width.into())?)
        } else {
            None
        };
        Ok(Self {
            dui_du_cpb_removal_delay_increment: delays,
            dui_dpb_output_du_delay: output,
        })
    }
}

/// H.266 V4 D.5.1. The index is self-contained.
#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "decoding_unit_info", spec = media_standards::H266_V4, syntax = "Annex D.5.1", semantics = "Annex D.5.2")]
pub struct VvcDecodingUnitInfo {
    /// Zero-based index of a decoding unit in the current access unit.
    #[wire(domain = Identifier)]
    pub dui_decoding_unit_idx: u32,
    /// None until the active BP selects an unambiguous layout.
    #[wire(domain = Structure)]
    pub delays: Option<Box<VvcDecodingUnitDelays>>,
    #[wire(skip)]
    index_bits: u8,
}

impl VvcDecodingUnitInfo {
    pub(super) fn index(c: &mut impl BitCursor) -> WireCodecResult<u32> {
        c.try_map_ue(Self::F.dui_decoding_unit_idx, |v| {
            u32::try_from(v).map_err(|_| WireCodecError::InvalidData("VVC DU index out of range"))
        })
    }

    pub(super) fn read(
        c: &mut SeiReader<'_>,
        layout: Option<(VvcDecodingUnitLayout, u8)>,
    ) -> WireCodecResult<Self> {
        let start = c.logical_bits_read();
        let dui_decoding_unit_idx = Self::index(c)?;
        // The largest u32 ue(v) occupies 65 bits.
        let index_bits = (c.logical_bits_read() - start) as u8;
        let delays = layout
            .map(|(layout, tid)| {
                c.scope(Self::F.delays, |c| {
                    VvcDecodingUnitDelays::decode(c, layout, tid).map(Box::new)
                })
            })
            .transpose()?;
        Ok(Self {
            dui_decoding_unit_idx,
            delays,
            index_bits,
        })
    }
}

/// The index and its exact endpoint, also retained for omitted details.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VvcDecodingUnitPrefix {
    /// Zero-based index of a decoding unit in the current access unit.
    pub dui_decoding_unit_idx: u32,
    index_bits: u8,
}

impl VvcDecodingUnitPrefix {
    /// Resume on the logical RBSP payload already obtained for D.2.2.
    /// The ordinary and original-EBSP inspection paths share the same
    /// conditional grammar. No decoding of the index or copy of the payload.
    pub fn decode_delays(
        self,
        rbsp: &[u8],
        layout: VvcDecodingUnitLayout,
        temporal_id: u8,
    ) -> WireCodecResult<VvcDecodingUnitDelays> {
        let suffix = rbsp
            .get(usize::from(self.index_bits / 8)..)
            .ok_or(WireCodecError::InvalidData("missing VVC DUI payload"))?;
        let mut c = MsbBitReader::new(suffix);
        c.skip_bits(u32::from(self.index_bits % 8))?;
        let delays = VvcDecodingUnitDelays::decode(&mut c, layout, temporal_id)?;
        // Annex D.2 only constrains the last byte of a non-empty
        // extension. Use the shared marker check, including a partial byte.
        if let Some(last) = suffix.last()
            && c.remaining_bits() > 0
        {
            wire_codec::decode_rbsp(std::slice::from_ref(last), |tail| {
                tail.skip_bits(8 - c.remaining_bits().min(8) as u32)?;
                crate::payload_extension(tail, 1)
            })?;
        }
        Ok(delays)
    }
}

// Only store extra records beyond the optional detail budget. Even if
// the bounded payload is malformed its missing index must not disappear.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Record {
    size: u32,
    offset: u32,
    info: Option<VvcDecodingUnitPrefix>,
}

impl Record {
    fn direct(header: SeiPayload, offset: u32, data: &SeiData<VvcSeiPayload>) -> Option<Self> {
        let info = match data {
            SeiData::Codec(VvcSeiPayload::DecodingUnitInfo(info)) => Some(VvcDecodingUnitPrefix {
                dui_decoding_unit_idx: info.dui_decoding_unit_idx,
                index_bits: info.index_bits,
            }),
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

    pub(super) fn payload(self) -> WireCodecResult<(SeiPayload, u32, VvcDecodingUnitPrefix)> {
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
