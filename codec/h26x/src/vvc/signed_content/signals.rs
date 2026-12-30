//! Compact declarations for H.274 §8.37 membership checks. No UUID,
//! URI or signature data survives detail omission in this index.
use super::{
    VvcSignedContentInitialization as Init, VvcSignedContentSelection as Select,
    VvcSignedContentVerification as Verify,
};
use crate::{
    SeiData, SeiPayload,
    vvc::{
        VvcSeiMessages, VvcSeiPayload, buffer_bytes,
        repetition::{additional, layer_mask},
    },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VvcSignedContentIgnore {
    /// Ignore the initialization itself.
    HashMethod,
    /// Also ignore the associated DSCS and DSCV messages.
    RetrievalMode,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VvcSignedContentStart {
    pub id: u8,
    pub substreams: u16,
    pub implicit: bool,
    pub start: bool,
    pub signing: bool,
    pub ignore_reason: Option<VvcSignedContentIgnore>,
}

/// The original message remains available at the logical payload offset.
/// An invalid message does not establish an ID or a verification period.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VvcSignedContentSignal {
    Initialization(VvcSignedContentStart),
    Selection(Select),
    Verification(Verify),
    InvalidInitialization,
    InvalidSelection,
    InvalidVerification,
}

impl VvcSignedContentSignal {
    pub fn id(self) -> Option<u8> {
        match self {
            Self::Initialization(v) => Some(v.id),
            Self::Selection(v) => Some(v.dscs_id),
            Self::Verification(v) => Some(v.dscv_id),
            _ => None,
        }
    }

    fn from_data(header: SeiPayload, data: &SeiData<VvcSeiPayload>) -> Option<Self> {
        match data {
            SeiData::Codec(VvcSeiPayload::SignedContentInitialization(v)) => {
                Some(Self::Initialization(VvcSignedContentStart {
                    id: v.dsci_id,
                    substreams: v.num_verification_substreams(),
                    implicit: v.dsci_vss_implicit_association_mode_flag,
                    start: v.dsci_signed_content_start_flag,
                    signing: v.dsci_sei_signing_flag,
                    ignore_reason: v.ignore_reason(),
                }))
            }
            SeiData::Codec(VvcSeiPayload::SignedContentSelection(v)) => Some(Self::Selection(*v)),
            SeiData::Codec(VvcSeiPayload::SignedContentVerification(v)) => {
                Some(Self::Verification(*v))
            }
            SeiData::Codec(VvcSeiPayload::Invalid(_)) => match header.kind {
                Init::PAYLOAD_TYPE => Some(Self::InvalidInitialization),
                Select::PAYLOAD_TYPE => Some(Self::InvalidSelection),
                Verify::PAYLOAD_TYPE => Some(Self::InvalidVerification),
                _ => None,
            },
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Record {
    offset: u32,
    ordinal: Option<u32>,
    additional: u64,
    subpictures: bool,
    signal: VvcSignedContentSignal,
}

#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub(in crate::vvc) struct Index(Vec<Record>);

impl Index {
    pub(in crate::vvc) fn heap_bytes(&self) -> usize {
        size_of::<Self>() + buffer_bytes(&self.0)
    }
}

impl VvcSeiMessages {
    // Charged to MAX_PU_PAYLOADS before insertion. A scalable wrapper can
    // contain these signals, but a processing-order chain is not executed.
    pub(in crate::vvc) fn index_signed_content(
        &mut self,
        header: SeiPayload,
        offset: u32,
        data: &SeiData<VvcSeiPayload>,
    ) {
        if let Some(signal) = VvcSignedContentSignal::from_data(header, data) {
            let ordinal = self.messages.len() as u32 + self.omitted_messages;
            self.signed_content
                .get_or_insert_with(Default::default)
                .0
                .push(Record {
                    offset,
                    ordinal: Some(ordinal),
                    additional: 0,
                    subpictures: false,
                    signal,
                });
        } else if let SeiData::Codec(VvcSeiPayload::ScalableNesting(sn)) = data
            && let Some(inner) = sn.nested.signed_content.as_deref()
        {
            let additional = additional(sn);
            let subpictures = sn.subpicture_ids().is_some();
            self.signed_content
                .get_or_insert_with(Default::default)
                .0
                .extend(inner.0.iter().map(|r| Record {
                    ordinal: None,
                    additional,
                    subpictures,
                    ..*r
                }));
        }
    }

    /// Logical payload byte, direct message ordinal (None for scalable
    /// nesting), layer mask, subpicture selection present, and syntax.
    /// Includes declarations past the optional display-detail budget.
    pub fn signed_content_payloads(
        &self,
        nal_layer_id: u8,
    ) -> impl Iterator<Item = (u32, Option<u32>, u64, bool, VvcSignedContentSignal)> + '_ {
        self.signed_content
            .iter()
            .flat_map(|records| records.0.iter())
            .map(move |r| {
                (
                    r.offset,
                    r.ordinal,
                    layer_mask(nal_layer_id, r.additional),
                    r.subpictures,
                    r.signal,
                )
            })
    }
}
