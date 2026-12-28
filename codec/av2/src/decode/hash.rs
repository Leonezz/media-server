//! AV2 v1.0.0 §6.16.13 covers visible output samples in Y, U, V order.
//! Verification never changes a picture or the decoder's reference state.

use std::fmt;

use md5::{Digest, Md5};

use super::{Av2ChromaFormat, DecodeError, OutputMode, Picture, Samples, Subsampling};
use crate::metadata::{Av2DecodedFrameHash, Av2HashType};

/// One comparison against a decoded frame hash metadata unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HashCheck {
    /// Single digest over all present planes, including for monochrome.
    Frame { matches: bool },
    /// Separate digests. Chroma, when present, is in U, V order.
    Planes { y: bool, chroma: Option<[bool; 2]> },
    /// The declared algorithm is reserved.
    Unsupported { hash_type: u8 },
    /// The requested side of grain synthesis is unavailable in this picture.
    WrongOutputMode,
    /// The declared plane list conflicts with the decoded chroma format.
    WrongPlaneCount,
}

type Md5Bytes = [u8; 16];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Digests {
    Monochrome([Md5Bytes; 1]),
    Color {
        frame: Md5Bytes,
        planes: [Md5Bytes; 3],
    },
}

/// MD5 values reusable for all declarations referring to the same output.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct FrameHashes {
    // A display that reused the original storage covers both output stages.
    only_for: Option<OutputMode>,
    digests: Digests,
}

impl fmt::Debug for FrameHashes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FrameHashes")
            .field("only_for", &self.only_for)
            .field("plane_count", &self.plane_hashes().len())
            .finish_non_exhaustive()
    }
}

impl FrameHashes {
    /// The whole-frame digest in transmitted byte order.
    pub fn frame_hash(&self) -> &[u8; 16] {
        match &self.digests {
            Digests::Monochrome([y]) => y,
            Digests::Color { frame, .. } => frame,
        }
    }

    /// Separate Y or Y, U, V digests in transmitted byte order.
    pub fn plane_hashes(&self) -> &[[u8; 16]] {
        match &self.digests {
            Digests::Monochrome(y) => y,
            Digests::Color { planes, .. } => planes,
        }
    }

    /// Require one ungrained declaration to prove all three colour planes.
    /// Use for every active raw hash on a show-existing instruction when
    /// [`Picture::requires_raw_hash`] is true and the producer is replayed
    /// independently. The instruction must first pass [`super::check_unit`].
    pub fn verify_required_raw(
        &self,
        expected: &Av2DecodedFrameHash,
    ) -> Result<HashCheck, DecodeError> {
        if expected.has_grain || !matches!(self.digests, Digests::Color { .. }) {
            return Err(DecodeError::RawHashMismatch);
        }
        let check = self.verify(expected);
        match check {
            HashCheck::Frame { matches: true }
            | HashCheck::Planes {
                y: true,
                chroma: Some([true, true]),
            } => Ok(check),
            _ => Err(DecodeError::RawHashMismatch),
        }
    }

    /// Compare without visiting the picture again. The monochrome flag
    /// selects the number of entries only for per-plane declarations.
    pub fn verify(&self, expected: &Av2DecodedFrameHash) -> HashCheck {
        if let Av2HashType::Reserved(_) = expected.hash_type {
            return HashCheck::Unsupported {
                hash_type: expected.hash_type.as_u8(),
            };
        }
        if self
            .only_for
            .is_some_and(|mode| (mode == OutputMode::Display) != expected.has_grain)
        {
            return HashCheck::WrongOutputMode;
        }
        if let Some(frame) = expected.frame_hash() {
            return HashCheck::Frame {
                matches: self.frame_hash() == frame,
            };
        }
        match (
            expected.is_monochrome,
            expected.plane_hashes(),
            self.plane_hashes(),
        ) {
            (true, Some([y]), [actual]) => HashCheck::Planes {
                y: y == actual,
                chroma: None,
            },
            (false, Some([y, u, v]), [a, b, c]) => HashCheck::Planes {
                y: y == a,
                chroma: Some([u == b, v == c]),
            },
            _ => HashCheck::WrongPlaneCount,
        }
    }
}

impl Picture {
    /// Hash the cropped rows once for both whole-frame and per-plane checks.
    /// Returns `Ok(None)` on cancellation without publishing partial values.
    /// Hash a reconstruction before `into_display` for ungrained declarations.
    /// An unchanged display also permits both values of `has_grain`.
    pub fn frame_hashes(
        &self,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> Result<Option<FrameHashes>, DecodeError> {
        let mut frame = Md5::new();
        if !self.hash_plane(0, cancelled, |bytes| frame.update(bytes))? {
            return Ok(None);
        }
        let digests = match self.chroma_format() {
            Av2ChromaFormat::Monochrome => Digests::Monochrome([frame.finalize().into()]),
            Av2ChromaFormat::Yuv420 | Av2ChromaFormat::Yuv422 | Av2ChromaFormat::Yuv444 => {
                // Y is the entire prefix of the combined digest. Snapshot
                // that state and continue it with both chroma planes.
                let mut planes = [[0; 16]; 3];
                planes[0] = frame.clone().finalize().into();
                for (component, digest) in planes.iter_mut().enumerate().skip(1) {
                    let mut plane = Md5::new();
                    if !self.hash_plane(component, cancelled, |bytes| {
                        frame.update(bytes);
                        plane.update(bytes);
                    })? {
                        return Ok(None);
                    }
                    *digest = plane.finalize().into();
                }
                Digests::Color {
                    frame: frame.finalize().into(),
                    planes,
                }
            }
        };
        let only_for = match self.samples {
            Samples::Original(_, OutputMode::Display) => None,
            _ => Some(self.output_mode()),
        };
        Ok(Some(FrameHashes { only_for, digests }))
    }

    fn hash_plane(
        &self,
        component: usize,
        cancelled: &mut dyn FnMut() -> bool,
        mut update: impl FnMut(&[u8]),
    ) -> Result<bool, DecodeError> {
        let (w, h) = Subsampling::plane(self.chroma_format(), component).size(self.size());
        let size = (w as usize, h as usize);
        match self.bit_depth() {
            8 => visit_rows(self.rows_u8(component), size, cancelled, update),
            10 => {
                // §6.16.13 requires low byte first, even on big-endian hosts.
                let mut buffer = [[0; 2]; 128];
                visit_rows(self.rows_u16(component), size, cancelled, |row| {
                    for samples in row.chunks(buffer.len()) {
                        let bytes = &mut buffer[..samples.len()];
                        for (dst, sample) in bytes.iter_mut().zip(samples) {
                            *dst = sample.to_le_bytes();
                        }
                        update(bytes.as_flattened());
                    }
                })
            }
            _ => Err(DecodeError::InconsistentPicture),
        }
    }
}

// A backend view can end early. Never publish the digest of a partial plane.
fn visit_rows<'a, T: 'a>(
    mut rows: impl Iterator<Item = &'a [T]>,
    (width, height): (usize, usize),
    cancelled: &mut dyn FnMut() -> bool,
    mut visit: impl FnMut(&[T]),
) -> Result<bool, DecodeError> {
    for _ in 0..height {
        if cancelled() {
            return Ok(false);
        }
        let row = rows
            .next()
            .filter(|row| row.len() == width)
            .ok_or(DecodeError::InconsistentPicture)?;
        visit(row);
    }
    Ok(true)
}
