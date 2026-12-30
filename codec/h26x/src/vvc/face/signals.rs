//! H.274 §8.36. Auxiliary fields needed after the display-detail limit.
//! The network, URI, coordinates and matrix values are never retained here.
use super::{
    VvcEnhancementMatrixLayout, VvcFaceKeypointLayout, VvcFaceMatrixLayout, VvcFacePrediction,
    VvcGenerativeEnhancementFaceVideo as Gefv, VvcGenerativeFaceVideo as Gfv, VvcNeuralMode,
    reserved,
};
use crate::{
    SeiData, SeiPayload,
    vvc::{VvcSeiMessages, VvcSeiPayload, buffer_bytes},
};
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VvcFaceVideoSignal {
    Face {
        id: u32,
        count: u16,
        base: bool,
        fusion: Option<bool>,
        network: Option<VvcNeuralMode>,
        chroma_key: bool,
        prediction: Option<VvcFacePrediction>,
    },
    Enhancement {
        id: u32,
        face_id: u32,
        count: u16,
        base: bool,
        network: Option<VvcNeuralMode>,
        prediction: Option<VvcFacePrediction>,
        /// Largest signalled magnitude, for checking inherited precision.
        pupil_max: Option<u64>,
    },
    InvalidFace,
    InvalidEnhancement,
}

impl VvcFaceVideoSignal {
    /// Identifies the GFV message instance to which this signal belongs.
    pub fn instance(self) -> Option<(u32, u16)> {
        match self {
            Self::Face { id, count, .. }
            | Self::Enhancement {
                face_id: id, count, ..
            } => Some((id, count)),
            _ => None,
        }
    }

    /// The ID is usable, but §8.36 delegates the transport mode to
    /// §8.28.1.2. An ignored base cannot supply any predictor or network.
    pub fn ignored_base(self) -> bool {
        matches!(
            self,
            Self::Face { id, base: true, .. } | Self::Enhancement { id, base: true, .. }
                if !reserved(id) && self.ignored()
        )
    }

    pub fn ignored(self) -> bool {
        match self {
            Self::Face { id, network, .. } | Self::Enhancement { id, network, .. } => {
                reserved(id) || matches!(network, Some(VvcNeuralMode::Reserved(_)))
            }
            _ => false,
        }
    }
}

/// Only parameters controlling the width, number or range of later syntax
/// elements. A non-base instance never publishes a replacement layout.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VvcFaceVideoLayout {
    Face {
        keypoints: Option<VvcFaceKeypointLayout>,
        matrices: Option<Arc<VvcFaceMatrixLayout>>,
    },
    Enhancement {
        matrices: Option<Arc<VvcEnhancementMatrixLayout>>,
        pupil_precision_minus1: Option<u8>,
    },
}

impl VvcFaceVideoLayout {
    pub fn retained_heap_bytes(&self) -> usize {
        match self {
            Self::Face { matrices, .. } => matrices.as_ref().map_or(0, |v| v.retained_heap_bytes()),
            Self::Enhancement { matrices, .. } => {
                matrices.as_ref().map_or(0, |v| v.retained_heap_bytes())
            }
        }
    }
}

/// A base layout obtained only from the checked wire syntax. Public
/// descriptor fields on their own cannot supply widths or loop bounds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VvcFaceVideoPredictor(VvcFaceVideoLayout);

impl VvcFaceVideoPredictor {
    pub fn layout(&self) -> &VvcFaceVideoLayout {
        &self.0
    }
    pub fn retained_heap_bytes(&self) -> usize {
        self.0.retained_heap_bytes()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Record {
    header: SeiPayload,
    offset: u32,
    signal: VvcFaceVideoSignal,
    layout: Option<VvcFaceVideoPredictor>,
}

impl Record {
    fn new(header: SeiPayload, offset: u32, data: &SeiData<VvcSeiPayload>) -> Option<Self> {
        use VvcFaceVideoSignal as S;
        let mut layout = None;
        let signal = match data {
            SeiData::Codec(VvcSeiPayload::GenerativeFaceVideo(v)) => {
                let base = v.gfv_base_pic_flag == Some(true);
                if base && !v.ignored() {
                    layout = Some(VvcFaceVideoLayout::Face {
                        keypoints: v.keypoints.as_ref().and_then(|p| p.layout),
                        matrices: v.matrices.as_ref().and_then(|m| m.layout.clone()),
                    });
                }
                S::Face {
                    id: v.gfv_id,
                    count: v.gfv_cnt,
                    base,
                    fusion: v.gfv_fusion_pic_flag,
                    network: v.gfv_nn_mode_idc,
                    chroma_key: v.chroma_key.is_some(),
                    prediction: v.needs_prediction(),
                }
            }
            SeiData::Codec(VvcSeiPayload::GenerativeEnhancementFaceVideo(v)) => {
                let base = v.gefv_base_pic_flag == Some(true);
                if base && !v.ignored() {
                    layout = Some(VvcFaceVideoLayout::Enhancement {
                        matrices: v.matrices.as_ref().and_then(|m| m.layout.clone()),
                        pupil_precision_minus1: v.gefv_pupil_coordinate_precision_factor_minus1,
                    });
                }
                S::Enhancement {
                    id: v.gefv_id,
                    face_id: v.gefv_gfv_id,
                    count: v.gefv_gfv_cnt,
                    base,
                    network: v.gefv_nn_mode_idc,
                    prediction: v.needs_prediction(),
                    pupil_max: [
                        v.gefv_pupil_left_eye_dx_coordinate_abs,
                        v.gefv_pupil_left_eye_dy_coordinate_abs,
                        v.gefv_pupil_right_eye_dx_coordinate_abs,
                        v.gefv_pupil_right_eye_dy_coordinate_abs,
                    ]
                    .into_iter()
                    .flatten()
                    .max(),
                }
            }
            SeiData::Codec(VvcSeiPayload::Invalid(_)) => match header.kind {
                Gfv::PAYLOAD_TYPE => S::InvalidFace,
                Gefv::PAYLOAD_TYPE => S::InvalidEnhancement,
                _ => return None,
            },
            _ => return None,
        };
        Some(Self {
            header,
            offset,
            signal,
            layout: layout.map(VvcFaceVideoPredictor),
        })
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(in crate::vvc) struct Index {
    records: Vec<Record>,
    omitted_bytes: usize,
}

impl Index {
    pub(in crate::vvc) fn heap_bytes(&self) -> usize {
        size_of::<Self>() + buffer_bytes(&self.records) + self.omitted_bytes
    }
}

impl VvcSeiMessages {
    pub(in crate::vvc) fn index_face_video(
        &mut self,
        header: SeiPayload,
        offset: u32,
        data: &SeiData<VvcSeiPayload>,
        omitted: bool,
    ) {
        if let Some(record) = Record::new(header, offset, data) {
            let index = self.face_video.get_or_insert_with(Default::default);
            if omitted && let Some(layout) = &record.layout {
                index.omitted_bytes += layout.retained_heap_bytes();
            }
            index.records.push(record);
        }
    }

    /// Direct suffix messages in decoding order, including those after
    /// optional detail omission. Offsets are logical bytes in this RBSP.
    pub fn face_video_payloads(
        &self,
    ) -> impl Iterator<
        Item = (
            SeiPayload,
            u32,
            VvcFaceVideoSignal,
            Option<&VvcFaceVideoPredictor>,
        ),
    > + '_ {
        self.face_video
            .iter()
            .flat_map(|i| i.records.iter())
            .map(|r| (r.header, r.offset, r.signal, r.layout.as_ref()))
    }
}
