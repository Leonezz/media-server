//! H.274 §8.30.2 and H.266 D.12.13. These child messages are part of
//! processing chains only. Their interpretation has no outer SEI side effects.
use std::sync::Arc;
use wire_codec::{BitCursor, BitRead, RbspByteCursor, WireCodecError, WireCodecResult, WireSchema};

use super::{Lookup, VvcPayloadSyntax, VvcSei, VvcSeiPayload, detail_bytes};
use crate::{Sei, SeiData, SeiMessage, SeiPayload, SeiReader, extended_value};

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name="processing_order_nesting",spec=media_standards::H274_V4,syntax="8.30.2.1",semantics="8.30.2.2")]
#[wire_transient(
    pon_num_po_ids_minus1,
    domain = Numeric,
    doc = "Number of target chain identifiers minus one."
)]
#[wire_transient(pon_num_seis_minus1, domain = Numeric, doc = "Number of PON-nested messages minus one.")]
#[wire_scope(targets, doc = "Target chain identifiers in bitstream order.")]
pub struct VvcProcessingOrderNesting {
    /// Target IDs in the containing CLVS. Not every chain has to be present.
    #[wire(domain = Identifier)]
    pub pon_target_po_id: Box<[u8]>,
    /// Each child starts with its own processing order.
    #[wire(domain = Structure)]
    pub entries: Box<[VvcProcessingChild]>,
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name="pon_entry",spec=media_standards::H274_V4,syntax="8.30.2.1",semantics="8.30.2.2")]
pub struct VvcProcessingChild {
    /// Stage within each associated processing chain.
    #[wire(domain = Numeric)]
    pub pon_processing_order: u8,
    /// One sei_message() with a bounded payload in the same RBSP.
    #[wire(domain = Structure, rename = "sei_pon_nested_message")]
    pub message: VvcProcessingMessage,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VvcProcessingMessage {
    pub header: SeiPayload,
    /// First payload byte, relative to the unescaped RBSP of the carrier NAL.
    pub rbsp_offset: u32,
    /// Known syntax before any extensions or uninterpreted tail.
    pub interpreted_bits: u32,
    pub detail: VvcProcessingDetail,
    // Only needed when the detailed child was omitted.
    omitted_neural: Option<VvcProcessingNeural>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VvcProcessingDetail {
    /// Same data as for an ordinary message, including Invalid and Opaque.
    Parsed(Box<SeiData<VvcSeiPayload>>),
    /// Another PON or scalable nesting inside PON. Its payload is bounded
    /// and traced as opaque. This is an implementation limit, not a ban.
    UnsupportedContainer,
    /// The child was parsed and validated but exceeded the detail budget.
    Omitted,
}

/// Minimal chain-local evidence for §8.30.1.2, even after omission of
/// child detail. No model, URI, prompt or activation extension is retained.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VvcProcessingNeural {
    Characteristics {
        id: u32,
        base: bool,
        /// Explicit values only, in human and machine order.
        suitability: Option<[super::processing::VvcProcessingSuitability; 2]>,
    },
    /// An actual activation. A cancellation does not target a model.
    Activation { target_id: u32, base: bool },
}

impl VvcProcessingNeural {
    fn from_data(data: &SeiData<VvcSeiPayload>) -> Option<Self> {
        match data {
            SeiData::Codec(VvcSeiPayload::NeuralFilterCharacteristics(c)) if !c.ignored() => {
                Some(Self::Characteristics {
                    id: c.nnpfc_id,
                    base: c.nnpfc_base_flag,
                    suitability: c.properties.as_ref().and_then(|p| p.explicit_suitability()),
                })
            }
            SeiData::Codec(VvcSeiPayload::NeuralFilterActivation(a)) => Some(Self::Activation {
                target_id: a.nnpfa_target_id,
                base: a.activation.as_ref()?.nnpfa_target_base_flag,
            }),
            _ => None,
        }
    }
}

impl VvcProcessingMessage {
    /// The child is usable only in a matching PON stage, never as an
    /// activation in the enclosing picture's ordinary NNPF catalogue.
    pub fn neural(&self) -> Option<VvcProcessingNeural> {
        match &self.detail {
            VvcProcessingDetail::Parsed(data) => VvcProcessingNeural::from_data(data),
            _ => self.omitted_neural,
        }
    }

    fn detail_bytes(&self) -> usize {
        match &self.detail {
            VvcProcessingDetail::Parsed(data) => size_of_val(data.as_ref()) + detail_bytes(data),
            _ => 0,
        }
    }

    fn decode(
        c: &mut SeiReader<'_>,
        placement: VvcSei,
        nal_layer_id: Option<u8>,
        timing: Option<Lookup<'_>>,
        left: &mut usize,
    ) -> WireCodecResult<Self> {
        let kind = extended_value(c, SeiPayload::F.kind, &[], Some(placement))?;
        let syntax = match placement.syntax(kind) {
            VvcPayloadSyntax::NeuralFilterActivation { .. } => {
                VvcPayloadSyntax::NeuralFilterActivation { pon: true }
            }
            syntax => syntax,
        };
        if matches!(syntax, VvcPayloadSyntax::Reserved) {
            let other = match placement {
                VvcSei::Prefix => VvcSei::Suffix,
                VvcSei::Suffix => VvcSei::Prefix,
            };
            // D.12.13 constrains placement, not membership of the SPO type
            // list. A genuinely unassigned type can still be skipped.
            if !matches!(other.syntax(kind), VvcPayloadSyntax::Reserved) {
                return Err(c.field_error(
                    SeiPayload::F.kind,
                    WireCodecError::InvalidData("PON child incompatible with SEI NAL type"),
                ));
            }
        }
        let size = extended_value(c, SeiPayload::F.size, &[], None)?;
        let header = SeiPayload { kind, size };
        // One scalable shell may itself contain PON. Never descend from a
        // PON child into a second container, including via scalable nesting.
        let envelope = matches!(
            syntax,
            VvcPayloadSyntax::ScalableNesting(_) | VvcPayloadSyntax::ProcessingOrderNesting(_)
        );
        let syntax = if envelope {
            VvcPayloadSyntax::Other("uninterpreted PON container")
        } else {
            syntax
        };
        let before = c.logical_bits_read();
        let SeiMessage {
            rbsp_offset,
            interpreted_bits,
            data,
            ..
        } = c.with_rbsp_bytes(size as usize, |c| {
            c.scope(Sei::<()>::F.payload, |c| {
                let (message, result) = syntax.read_value(c, header, nal_layer_id, timing, *left);
                // The common reader retains a malformed optional interpretation
                // as Invalid only if the complete child payload was consumed.
                if !c.is_byte_aligned() || (c.logical_bits_read() - before) / 8 != size {
                    result?;
                    return Err(WireCodecError::InvalidData("incomplete PON child payload"));
                }
                Ok(message)
            })
        })?;
        let mut omitted_neural = None;
        let detail = if envelope {
            VvcProcessingDetail::UnsupportedContainer
        } else if let Some(remaining) = left.checked_sub(size_of_val(&data) + detail_bytes(&data)) {
            *left = remaining;
            VvcProcessingDetail::Parsed(Box::new(data))
        } else {
            omitted_neural = VvcProcessingNeural::from_data(&data);
            VvcProcessingDetail::Omitted
        };
        Ok(Self {
            omitted_neural,
            header,
            rbsp_offset,
            interpreted_bits,
            detail,
        })
    }
}

impl VvcProcessingOrderNesting {
    pub const PAYLOAD_TYPE: u32 = 214;

    fn overhead(ids: usize, entries: usize) -> usize {
        2 * size_of::<usize>() + size_of::<Self>() + ids + entries * size_of::<VvcProcessingChild>()
    }

    pub(super) fn detail_bytes(&self) -> usize {
        Self::overhead(self.pon_target_po_id.len(), self.entries.len())
            + self
                .entries
                .iter()
                .map(|x| x.message.detail_bytes())
                .sum::<usize>()
    }

    pub(super) fn decode(
        c: &mut SeiReader<'_>,
        placement: VvcSei,
        nal_layer_id: Option<u8>,
        timing: Option<Lookup<'_>>,
        budget: usize,
    ) -> WireCodecResult<Arc<Self>> {
        let f = Self::F;
        let count = u32::from(c.u8_bits(f.pon_num_po_ids_minus1, 8)?) + 1;
        let mut targets = Vec::with_capacity(count as usize);
        for i in 0..count {
            targets.push(c.scope_indexed(f.targets, i, |c| c.u8_bits(f.pon_target_po_id, 8))?);
        }
        let count = u32::from(c.u8_bits(f.pon_num_seis_minus1, 8)?) + 1;
        let mut entries = Vec::with_capacity(count as usize);
        let mut left = budget.saturating_sub(Self::overhead(targets.len(), count as usize));
        let mut previous = 0;
        for i in 0..count {
            entries.push(c.scope_indexed(f.entries, i, |c| -> WireCodecResult<_> {
                let child = VvcProcessingChild::F;
                let pon_processing_order = c.try_map_bits(child.pon_processing_order, 8, |v| {
                    let order = v as u8;
                    (order >= previous)
                        .then_some(order)
                        .ok_or(WireCodecError::InvalidData(
                            "decreasing PON processing order",
                        ))
                })?;
                previous = pon_processing_order;
                let message = c.scope(child.message, |c| {
                    VvcProcessingMessage::decode(c, placement, nal_layer_id, timing, &mut left)
                })?;
                Ok(VvcProcessingChild {
                    pon_processing_order,
                    message,
                })
            })?);
        }
        Ok(Arc::new(Self {
            pon_target_po_id: targets.into_boxed_slice(),
            entries: entries.into_boxed_slice(),
        }))
    }
}

/// Evidence for chain binding. Child details can be omitted without dropping
/// the header, logical range or stage that the association depends on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VvcProcessingSignal {
    Order(Arc<super::VvcSeiProcessingOrder>),
    Nesting(Arc<VvcProcessingOrderNesting>),
    /// A malformed first order cannot prove which IDs were absent.
    InvalidOrder,
}

impl VvcProcessingSignal {
    pub(super) fn relevant(kind: u32) -> bool {
        matches!(
            kind,
            super::VvcSeiProcessingOrder::PAYLOAD_TYPE | VvcProcessingOrderNesting::PAYLOAD_TYPE
        )
    }

    fn get(header: SeiPayload, data: &SeiData<VvcSeiPayload>) -> Option<Self> {
        match data {
            SeiData::Codec(VvcSeiPayload::ProcessingOrder(order)) => {
                Some(Self::Order(order.clone()))
            }
            SeiData::Codec(VvcSeiPayload::ProcessingOrderNesting(pon)) => {
                Some(Self::Nesting(pon.clone()))
            }
            SeiData::Codec(VvcSeiPayload::Invalid(_))
                if header.kind == super::VvcSeiProcessingOrder::PAYLOAD_TYPE =>
            {
                Some(Self::InvalidOrder)
            }
            _ => None,
        }
    }

    fn compact(&self) -> Self {
        if let Self::Nesting(pon) = self
            && pon
                .entries
                .iter()
                .any(|e| matches!(e.message.detail, VvcProcessingDetail::Parsed(_)))
        {
            // The entire scalable wrapper was dropped. The PON parser could
            // not have known this before its siblings were read.
            let entries = pon
                .entries
                .iter()
                .map(|e| {
                    let m = &e.message;
                    VvcProcessingChild {
                        pon_processing_order: e.pon_processing_order,
                        message: VvcProcessingMessage {
                            header: m.header,
                            omitted_neural: m.neural(),
                            rbsp_offset: m.rbsp_offset,
                            interpreted_bits: m.interpreted_bits,
                            detail: if matches!(m.detail, VvcProcessingDetail::UnsupportedContainer)
                            {
                                VvcProcessingDetail::UnsupportedContainer
                            } else {
                                VvcProcessingDetail::Omitted
                            },
                        },
                    }
                })
                .collect();
            return Self::Nesting(Arc::new(VvcProcessingOrderNesting {
                pon_target_po_id: pon.pon_target_po_id.clone(),
                entries,
            }));
        }
        self.clone()
    }

    fn bytes(&self) -> usize {
        match self {
            Self::Order(value) => value.detail_bytes(),
            Self::Nesting(value) => value.detail_bytes(),
            Self::InvalidOrder => 0,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Index {
    omitted: Vec<(u32, VvcProcessingSignal)>,
    extra: usize,
}

impl Index {
    pub(super) fn heap_bytes(&self) -> usize {
        size_of::<Self>() + super::buffer_bytes(&self.omitted) + self.extra
    }

    fn keep(&mut self, offset: u32, signal: VvcProcessingSignal) {
        // These entries are association evidence, not optional display
        // details. The PU and target limits charge each envelope, stage
        // and target ID before this call. Prefixes take at most 32 bytes
        // per stage and no child payload allocation survives compaction.
        let compact = signal.compact();
        self.extra += compact.bytes();
        self.omitted.push((offset, compact));
    }
}

impl super::VvcSeiMessages {
    pub(super) fn index_processing(
        &mut self,
        header: SeiPayload,
        offset: u32,
        data: &SeiData<VvcSeiPayload>,
        omitted: bool,
    ) {
        if let Some(signal) = VvcProcessingSignal::get(header, data) {
            let index = self.processing.get_or_insert_with(Default::default);
            if omitted {
                index.keep(offset, signal);
            }
        } else if let SeiData::Codec(VvcSeiPayload::ScalableNesting(sn)) = data
            && let Some(children) = sn.nested.processing.as_deref()
        {
            let index = self.processing.get_or_insert_with(Default::default);
            if omitted {
                for m in &sn.nested.messages {
                    if let Some(signal) = VvcProcessingSignal::get(m.header, &m.data) {
                        index.keep(m.rbsp_offset, signal);
                    }
                }
                for (offset, signal) in &children.omitted {
                    index.keep(*offset, signal.clone());
                }
            }
        }
    }

    /// Local chain declarations and containers. The offset addresses the first
    /// logical payload byte in this NAL. Layer and subpicture selections use
    /// the same conventions as layer_payloads(), without ordinary SEI effects.
    pub fn processing_payloads(
        &self,
        nal_layer_id: u8,
    ) -> impl Iterator<Item = (SeiPayload, u32, u64, &[u16], VvcProcessingSignal)> + '_ {
        self.processing
            .iter()
            .flat_map(move |_| self.layer_records(nal_layer_id, VvcProcessingSignal::relevant))
            .filter_map(move |(header, offset, layers, ids)| {
                let signal = self.signal_at(
                    offset,
                    |list| {
                        let records = &list.processing.as_ref()?.omitted;
                        let i = records.binary_search_by_key(&offset, |e| e.0).ok()?;
                        Some(records[i].1.clone())
                    },
                    |data| VvcProcessingSignal::get(header, data),
                )?;
                Some((header, offset, layers, ids, signal))
            })
    }
}
