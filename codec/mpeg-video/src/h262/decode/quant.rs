//! H.262 §§6.3.11, 7.3.1 and 7.4.2. Matrix downloads always use the
//! default zig-zag, even in a picture using the alternate coefficient scan.
use super::Plane;
use crate::h262::{
    QuantMatrixExtension, QuantiserMatrix, Sequence,
    codes::ChromaFormat,
    matrices::{Downloads, Matrices, Pair},
    sequence::MatrixKind,
};
use crate::{VideoResult, error::invalid};
use codec_dct::{AREA, ZIG_ZAG};
use std::fmt;

pub(super) type Weights = [u8; AREA];
const DEFAULT_INTRA: Weights = [
    8, 16, 19, 22, 26, 27, 29, 34, 16, 16, 22, 24, 27, 29, 34, 37, 19, 22, 26, 27, 29, 34, 34, 38,
    22, 22, 26, 27, 29, 34, 37, 40, 22, 26, 27, 29, 32, 35, 40, 48, 26, 27, 29, 32, 35, 40, 48, 58,
    26, 27, 29, 34, 38, 46, 56, 69, 27, 29, 35, 38, 46, 56, 69, 83,
];
const DEFAULT_NON_INTRA: Weights = [16; AREA];

fn download(kind: MatrixKind, table: &QuantiserMatrix) -> VideoResult<Weights> {
    let mut out = [0; AREA];
    for (scan, &pos) in ZIG_ZAG.iter().enumerate() {
        out[pos] = kind.check(scan, table.coefficient[scan])?;
    }
    Ok(out)
}

/// Effective matrices at one point in the video sequence. A new sequence
/// header always resets any preceding picture-level overrides.
#[derive(Clone, PartialEq, Eq)]
pub struct Quantisers(Matrices<Weights>);

impl fmt::Debug for Quantisers {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Quantisers")
            .field("separate_chroma", &self.0.separate.is_some())
            .finish_non_exhaustive()
    }
}

impl Quantisers {
    pub fn try_new(sequence: Sequence<'_>) -> VideoResult<Self> {
        Ok(Self(Matrices::try_new(
            sequence,
            Pair {
                intra: DEFAULT_INTRA,
                non_intra: DEFAULT_NON_INTRA,
            },
            download,
        )?))
    }

    /// Apply all four updates in bitstream order. A common update
    /// replaces the corresponding chroma values too, unless the same
    /// extension subsequently supersedes them. The original is immutable.
    pub fn updated(&self, update: &QuantMatrixExtension) -> VideoResult<Self> {
        self.0.updated(update, download).map(Self)
    }

    pub(super) fn prepare(raw: &Downloads) -> VideoResult<Self> {
        let pair = |p: &Pair<Option<QuantiserMatrix>>| -> VideoResult<_> {
            Ok(Pair {
                intra: p
                    .intra
                    .as_ref()
                    .map(|m| download(MatrixKind::Intra, m))
                    .transpose()?
                    .unwrap_or(DEFAULT_INTRA),
                non_intra: p
                    .non_intra
                    .as_ref()
                    .map(|m| download(MatrixKind::NonIntra, m))
                    .transpose()?
                    .unwrap_or(DEFAULT_NON_INTRA),
            })
        };
        Ok(Self(Matrices {
            common: pair(&raw.common)?,
            separate: raw.separate.as_ref().map(pair).transpose()?,
        }))
    }

    pub(super) fn check(&self, chroma: ChromaFormat) -> VideoResult<()> {
        if self.0.separate.is_some() != (chroma != ChromaFormat::Yuv420) {
            return Err(invalid("quantiser chroma format", u8::from(chroma)));
        }
        Ok(())
    }

    pub(super) fn weights(&self, component: Plane, intra: bool) -> &Weights {
        let tables = match component {
            Plane::Luma => &self.0.common,
            Plane::Cb | Plane::Cr => self.0.separate.as_ref().unwrap_or(&self.0.common),
        };
        if intra {
            &tables.intra
        } else {
            &tables.non_intra
        }
    }
}
