//! ISO/IEC 23003-1 §6.1, ISO/IEC 23003-2 Annex B. LD-MPS uses
//! frequency pairs and backward prediction, including the second set of
//! a data pair. Retain only the full-resolution, fine-scale predictors.
use super::{BandIndices, Direction, Encoding, ExtensionPayload, Group, ParameterData};
use crate::spatial::{BandLayout, Kind, Prediction, Quantizer};

#[derive(Default)]
pub(in crate::decode) struct History {
    pub cld: BandIndices,
    pub icc: BandIndices,
    pub gain: BandIndices,
}

impl History {
    /// A fragment or replacement header breaks prediction. A missing tail
    /// invalidates only the downmix gain, after both OTT vectors have ended.
    pub(in crate::decode) fn last(extensions: &[ExtensionPayload]) -> Option<Self> {
        let spatial = extensions
            .iter()
            .rev()
            .find_map(|e| e.ld_spatial.as_deref())?;
        let Some(frame) = &spatial.spatial_frame else {
            return Some(Self::default());
        };
        let last = |data: &ParameterData| data.indices.last().cloned().unwrap_or_default();
        Some(Self {
            cld: last(&frame.ott_cld),
            icc: last(&frame.ott_icc),
            gain: frame
                .tail
                .as_ref()
                .ok()
                .and_then(|tail| tail.arbitrary_downmix.as_ref())
                .map(last)
                .unwrap_or_default(),
        })
    }
}

impl Group {
    pub(super) fn resolve(
        &self,
        kind: Kind,
        bands: usize,
        initial: &BandIndices,
        sets: &mut Vec<BandIndices>,
    ) -> Result<(), i8> {
        let layout = BandLayout {
            quantizer: Quantizer {
                kind,
                coarse: self.bs_quant_coarse,
            },
            stride: self.bs_freq_res_stride,
            bands,
        };
        match &self.encoding {
            Encoding::Pcm(pcm) => {
                for vector in &pcm.pcm_value {
                    sets.push(layout.pcm(vector)?);
                }
            }
            Encoding::Huffman(data) => {
                for v in &data.vectors {
                    let prediction = match v.diff_type {
                        Direction::Frequency => Prediction::Frequency,
                        Direction::Time => Prediction::Backwards(sets.last().unwrap_or(initial)),
                    };
                    sets.push(layout.differential(
                        v.huff_part0,
                        v.differences(),
                        prediction,
                        &[],
                    )?);
                }
            }
        }
        Ok(())
    }
}
