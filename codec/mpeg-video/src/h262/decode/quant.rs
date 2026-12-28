//! H.262 §§6.3.11, 7.3.1 and 7.4.2. Matrix downloads always use the
//! default zig-zag, even in a picture using the alternate coefficient scan.
use super::Plane;
use crate::h262::{
    QuantMatrixExtension, QuantiserMatrix, Sequence, codes::ChromaFormat, sequence::MatrixKind,
};
use crate::{
    VideoResult,
    error::{invalid, unsupported},
};
use codec_dct::{AREA, ZIG_ZAG};
use std::fmt;

pub(super) type Weights = [u8; AREA];
const DEFAULT_INTRA: Weights = [
    8, 16, 19, 22, 26, 27, 29, 34, 16, 16, 22, 24, 27, 29, 34, 37, 19, 22, 26, 27, 29, 34, 34, 38,
    22, 22, 26, 27, 29, 34, 37, 40, 22, 26, 27, 29, 32, 35, 40, 48, 26, 27, 29, 32, 35, 40, 48, 58,
    26, 27, 29, 34, 38, 46, 56, 69, 27, 29, 35, 38, 46, 56, 69, 83,
];
const DEFAULT_NON_INTRA: Weights = [16; AREA];

#[derive(Clone, Copy, PartialEq, Eq)]
struct Pair {
    intra: Weights,
    non_intra: Weights,
}

impl Pair {
    fn download(&mut self, kind: MatrixKind, table: &QuantiserMatrix) -> VideoResult<()> {
        let slot = match kind {
            MatrixKind::Intra => &mut self.intra,
            MatrixKind::NonIntra => &mut self.non_intra,
        };
        for (scan, &pos) in ZIG_ZAG.iter().enumerate() {
            slot[pos] = kind.check(scan, table.coefficient[scan])?;
        }
        Ok(())
    }
}

/// Effective matrices at one point in the video sequence. A new sequence
/// header always resets any preceding picture-level overrides.
#[derive(Clone, PartialEq, Eq)]
pub struct Quantisers {
    common: Pair,
    separate: Option<Pair>,
}

impl fmt::Debug for Quantisers {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Quantisers")
            .field("separate_chroma", &self.separate.is_some())
            .finish_non_exhaustive()
    }
}

impl Quantisers {
    pub fn try_new(sequence: Sequence<'_>) -> VideoResult<Self> {
        let mut common = Pair {
            intra: DEFAULT_INTRA,
            non_intra: DEFAULT_NON_INTRA,
        };
        let header = sequence.header();
        if let Some(m) = header.intra_quantiser_matrix.as_deref() {
            common.download(MatrixKind::Intra, m)?;
        }
        if let Some(m) = header.non_intra_quantiser_matrix.as_deref() {
            common.download(MatrixKind::NonIntra, m)?;
        }
        let separate = match sequence.extension().chroma_format {
            ChromaFormat::Yuv420 => None,
            ChromaFormat::Yuv422 | ChromaFormat::Yuv444 => Some(common),
            ChromaFormat::Reserved(v) => return Err(unsupported("chroma_format", v)),
        };
        Ok(Self { common, separate })
    }

    /// Apply all four updates in bitstream order. A common update
    /// replaces the corresponding chroma values too, unless the same
    /// extension subsequently supersedes them. The original is immutable.
    pub fn updated(&self, update: &QuantMatrixExtension) -> VideoResult<Self> {
        let mut next = self.clone();
        if let Some(m) = update.intra_quantiser_matrix.as_deref() {
            next.common.download(MatrixKind::Intra, m)?;
            if let Some(c) = &mut next.separate {
                c.intra = next.common.intra;
            }
        }
        if let Some(m) = update.non_intra_quantiser_matrix.as_deref() {
            next.common.download(MatrixKind::NonIntra, m)?;
            if let Some(c) = &mut next.separate {
                c.non_intra = next.common.non_intra;
            }
        }
        if let Some(m) = update.chroma_intra_quantiser_matrix.as_deref() {
            let c = next
                .separate
                .as_mut()
                .ok_or_else(|| invalid("load_chroma_intra_quantiser_matrix", 1u8))?;
            c.download(MatrixKind::Intra, m)?;
        }
        if let Some(m) = update.chroma_non_intra_quantiser_matrix.as_deref() {
            let c = next
                .separate
                .as_mut()
                .ok_or_else(|| invalid("load_chroma_non_intra_quantiser_matrix", 1u8))?;
            c.download(MatrixKind::NonIntra, m)?;
        }
        Ok(next)
    }

    pub(super) fn check(&self, chroma: ChromaFormat) -> VideoResult<()> {
        if self.separate.is_some() != (chroma != ChromaFormat::Yuv420) {
            return Err(invalid("quantiser chroma format", u8::from(chroma)));
        }
        Ok(())
    }

    pub(super) fn weights(&self, component: Plane, intra: bool) -> &Weights {
        let tables = match component {
            Plane::Luma => &self.common,
            Plane::Cb | Plane::Cr => self.separate.as_ref().unwrap_or(&self.common),
        };
        if intra {
            &tables.intra
        } else {
            &tables.non_intra
        }
    }
}
