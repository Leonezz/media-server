//! Association evidence for H.274 §8.28. Uses the direct and scalable
//! message lists only: a processing-order container is a separate context.
use super::{
    VvcNeuralFilterActivation as Activation, VvcNeuralFilterCharacteristics as Characteristics,
    VvcNeuralFormat, VvcNeuralText,
};
use crate::vvc::{VvcSeiMessages, VvcSeiPayload, buffer_bytes};
use crate::{SeiData, SeiPayload};
use std::{ops::Range, sync::Arc};

/// Parsed association evidence even after optional display details run out.
/// An unreadable identifier must not be inferred from a previous message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VvcNeuralSignal {
    Characteristics(Arc<Characteristics>),
    Activation(Arc<Activation>),
    InvalidCharacteristics,
    InvalidActivation,
}

fn omit(value: &mut Option<VvcNeuralText>) {
    if let Some(text) = value {
        *text = VvcNeuralText::Omitted(text.byte_len());
    }
}

impl VvcNeuralFormat {
    /// §8.28.1.2. To compare explicitly updated properties with a base,
    /// compare both the returned fields and the bytes at the returned
    /// prompt range within each logical SEI payload. URI lengths and
    /// alignment preceding the properties need not match.
    pub fn comparison_fields(&self) -> (Self, Option<Range<usize>>) {
        let mut fields = self.clone();
        omit(&mut fields.tensor.nnpfc_prompt);
        let range = fields
            .tensor
            .prompt_byte
            .take()
            .zip(fields.tensor.nnpfc_prompt.as_ref())
            .map(|(offset, prompt)| {
                let len = prompt.byte_len();
                offset as usize..offset as usize + len as usize
            });
        (fields, range)
    }
}

impl VvcNeuralSignal {
    fn relevant(kind: u32) -> bool {
        matches!(
            kind,
            Characteristics::PAYLOAD_TYPE | Activation::PAYLOAD_TYPE
        )
    }

    fn get(header: SeiPayload, data: &SeiData<VvcSeiPayload>) -> Option<Self> {
        match data {
            SeiData::Codec(VvcSeiPayload::NeuralFilterCharacteristics(value)) => {
                Some(Self::Characteristics(value.clone()))
            }
            SeiData::Codec(VvcSeiPayload::NeuralFilterActivation(value)) => {
                Some(Self::Activation(value.clone()))
            }
            SeiData::Codec(VvcSeiPayload::Invalid(_)) => match header.kind {
                Characteristics::PAYLOAD_TYPE => Some(Self::InvalidCharacteristics),
                Activation::PAYLOAD_TYPE => Some(Self::InvalidActivation),
                _ => None,
            },
            _ => None,
        }
    }

    fn compact(&mut self) -> usize {
        match self {
            Self::Characteristics(c) => {
                let c = Arc::make_mut(c);
                omit(&mut c.nnpfc_uri);
                omit(&mut c.nnpfc_tag_uri);
                if let Some(p) = &mut c.properties {
                    omit(&mut p.format.tensor.nnpfc_prompt);
                    if let Some(m) = &mut p.metadata {
                        omit(&mut m.nnpfc_application_purpose_tag_uri);
                    }
                }
                c.detail_bytes()
            }
            Self::Activation(a) => {
                let a = Arc::make_mut(a);
                if let Some(ext) = a.activation.as_mut().and_then(|a| a.extension.as_mut()) {
                    omit(&mut ext.nnpfa_prompt);
                }
                a.detail_bytes()
            }
            _ => 0,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(in crate::vvc) struct Index {
    omitted: Vec<(u32, VvcNeuralSignal)>,
    extra: usize,
}

impl Index {
    pub(in crate::vvc) fn heap_bytes(&self) -> usize {
        size_of::<Self>() + buffer_bytes(&self.omitted) + self.extra
    }

    fn keep(&mut self, offset: u32, mut signal: VvcNeuralSignal) {
        self.extra += signal.compact();
        self.omitted.push((offset, signal));
    }
}

impl VvcSeiMessages {
    pub(in crate::vvc) fn index_neural(
        &mut self,
        header: SeiPayload,
        offset: u32,
        data: &SeiData<VvcSeiPayload>,
        omitted: bool,
    ) {
        if let Some(signal) = VvcNeuralSignal::get(header, data) {
            let index = self.neural.get_or_insert_with(Default::default);
            if omitted {
                index.keep(offset, signal);
            }
        } else if let SeiData::Codec(VvcSeiPayload::ScalableNesting(sn)) = data
            && let Some(children) = sn.nested.neural.as_deref()
        {
            let index = self.neural.get_or_insert_with(Default::default);
            if omitted {
                for m in &sn.nested.messages {
                    if let Some(signal) = VvcNeuralSignal::get(m.header, &m.data) {
                        index.keep(m.rbsp_offset, signal);
                    }
                }
                index.extra += children.extra;
                index.omitted.extend_from_slice(&children.omitted);
            }
        }
    }

    /// The payload offset is the first logical byte in this NAL's RBSP.
    /// Layer and subpicture selectors have the same meaning as in layer_payloads().
    pub fn neural_payloads(
        &self,
        nal_layer_id: u8,
    ) -> impl Iterator<Item = (SeiPayload, u32, u64, &[u16], VvcNeuralSignal)> + '_ {
        self.neural
            .iter()
            .flat_map(move |_| self.layer_records(nal_layer_id, VvcNeuralSignal::relevant))
            .filter_map(move |(header, offset, layers, ids)| {
                let signal = self.signal_at(
                    offset,
                    |list| {
                        let records = &list.neural.as_ref()?.omitted;
                        let i = records.binary_search_by_key(&offset, |e| e.0).ok()?;
                        Some(records[i].1.clone())
                    },
                    |data| VvcNeuralSignal::get(header, data),
                )?;
                Some((header, offset, layers, ids, signal))
            })
    }
}
