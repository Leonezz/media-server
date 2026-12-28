//! Matrix replacement in transmission order (§6.3.11). Keep the same
//! precedence for retained syntax and for prepared decoder coefficients.
use super::{
    QuantMatrixExtension, QuantiserMatrix, Sequence, codes::ChromaFormat, sequence::MatrixKind,
};
use crate::{
    VideoResult,
    error::{invalid, unsupported},
};

#[derive(Clone, PartialEq, Eq)]
pub(super) struct Pair<T> {
    pub intra: T,
    pub non_intra: T,
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct Matrices<T> {
    pub common: Pair<T>,
    pub separate: Option<Pair<T>>,
}

impl<T: Clone> Matrices<T> {
    pub fn try_new(
        sequence: Sequence<'_>,
        mut common: Pair<T>,
        load: impl Fn(MatrixKind, &QuantiserMatrix) -> VideoResult<T>,
    ) -> VideoResult<Self> {
        let header = sequence.header();
        if let Some(m) = header.intra_quantiser_matrix.as_deref() {
            common.intra = load(MatrixKind::Intra, m)?;
        }
        if let Some(m) = header.non_intra_quantiser_matrix.as_deref() {
            common.non_intra = load(MatrixKind::NonIntra, m)?;
        }
        let separate = match sequence.extension().chroma_format {
            ChromaFormat::Yuv420 => None,
            ChromaFormat::Yuv422 | ChromaFormat::Yuv444 => Some(common.clone()),
            ChromaFormat::Reserved(v) => return Err(unsupported("chroma_format", v)),
        };
        Ok(Self { common, separate })
    }

    /// Apply all four updates in bitstream order. A common update
    /// replaces the corresponding chroma values too, unless the same
    /// extension subsequently supersedes them. The original is immutable.
    pub fn updated(
        &self,
        update: &QuantMatrixExtension,
        load: impl Fn(MatrixKind, &QuantiserMatrix) -> VideoResult<T>,
    ) -> VideoResult<Self> {
        let mut next = self.clone();
        if let Some(m) = update.intra_quantiser_matrix.as_deref() {
            next.common.intra = load(MatrixKind::Intra, m)?;
            if let Some(c) = &mut next.separate {
                c.intra = next.common.intra.clone();
            }
        }
        if let Some(m) = update.non_intra_quantiser_matrix.as_deref() {
            next.common.non_intra = load(MatrixKind::NonIntra, m)?;
            if let Some(c) = &mut next.separate {
                c.non_intra = next.common.non_intra.clone();
            }
        }
        if let Some(m) = update.chroma_intra_quantiser_matrix.as_deref() {
            let c = next
                .separate
                .as_mut()
                .ok_or_else(|| invalid("load_chroma_intra_quantiser_matrix", 1u8))?;
            c.intra = load(MatrixKind::Intra, m)?;
        }
        if let Some(m) = update.chroma_non_intra_quantiser_matrix.as_deref() {
            let c = next
                .separate
                .as_mut()
                .ok_or_else(|| invalid("load_chroma_non_intra_quantiser_matrix", 1u8))?;
            c.non_intra = load(MatrixKind::NonIntra, m)?;
        }
        Ok(next)
    }
}

pub(super) type Downloads = Matrices<Option<QuantiserMatrix>>;

impl Downloads {
    pub fn from_sequence(sequence: Sequence<'_>) -> VideoResult<Self> {
        Self::try_new(
            sequence,
            Pair {
                intra: None,
                non_intra: None,
            },
            |_, m| Ok(Some(m.clone())),
        )
    }

    pub fn with_extension(&self, update: &QuantMatrixExtension) -> VideoResult<Self> {
        self.updated(update, |_, m| Ok(Some(m.clone())))
    }
}
