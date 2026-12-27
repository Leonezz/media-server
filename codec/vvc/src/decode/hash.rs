//! H.266 D.12.3 and H.274 §8.8 hashes cover the complete reconstructed
//! picture before application of the conformance window. Multiple hash
//! methods may be signalled for one picture, including in distinct NALs.
use codec_h26x::{VvcComponents, VvcPictureHash, VvcPictureHashes};
use oxideav_h266::{
    picture_hash::{PictureHashMethod, picture_hash},
    sei_payload::PictureHashValue,
};

use super::{DecodeError, Picture, Reconstruction, UNVERIFIED_BDPCM};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HashMethod {
    Md5,
    Crc,
    Checksum,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum HashError {
    #[error("invalid VVC decoded picture hash declaration")]
    Invalid,
    #[error("conflicting VVC decoded picture hashes for the same method")]
    Conflicting,
    #[error("VVC decoded picture hash component count conflicts with chroma format")]
    Components,
}

/// A per-method check of all coded components, including conformance padding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HashCheck {
    Compared {
        method: HashMethod,
        y: bool,
        chroma: Option<[bool; 2]>,
    },
    Unsupported {
        hash_type: u8,
    },
    Invalid(HashError),
}

pub(super) enum PictureHashes {
    Declared(VvcPictureHashes),
    Verified(Box<[HashCheck]>),
}

impl Picture {
    // A complete matching DPH can prove a result whose chroma edge
    // flags are unavailable. A good method must not hide a second
    // failed comparison, component-count error or declaration conflict.
    pub(super) fn verify_chroma(&mut self) -> Result<(), DecodeError> {
        let checks: Box<[_]> = self.hash_checks().collect();
        if checks.is_empty() {
            return Err(DecodeError::Unsupported(UNVERIFIED_BDPCM));
        }
        let mut verified = false;
        for check in &checks {
            match check {
                HashCheck::Compared {
                    y: true,
                    chroma: Some([true, true]),
                    ..
                } => verified = true,
                HashCheck::Unsupported { .. } => {}
                _ => return Err(DecodeError::UnverifiedChroma(checks)),
            }
        }
        if !verified {
            return Err(DecodeError::UnverifiedChroma(checks));
        }
        self.hashes = PictureHashes::Verified(checks);
        Ok(())
    }

    /// Compute on request, reusing checks required by chroma deblocking.
    /// Each method is evaluated once per traversal, irrespective of the
    /// number of identical declarations.
    pub fn hash_checks(&self) -> impl Iterator<Item = HashCheck> + '_ {
        let (saved, hashes) = match &self.hashes {
            PictureHashes::Declared(hashes) => (&[][..], *hashes),
            PictureHashes::Verified(checks) => (checks.as_ref(), VvcPictureHashes::default()),
        };
        let deferred = hashes.iter().map(|expected| match expected {
            VvcPictureHash::Invalid => HashCheck::Invalid(HashError::Invalid),
            VvcPictureHash::Conflicting => HashCheck::Invalid(HashError::Conflicting),
            VvcPictureHash::Reserved { hash_type, .. } => HashCheck::Unsupported { hash_type },
            VvcPictureHash::Md5(v) => {
                compare(&self.decoded, HashMethod::Md5, &v, PictureHashValue::Md5)
            }
            VvcPictureHash::Crc(v) => {
                compare(&self.decoded, HashMethod::Crc, &v, PictureHashValue::Crc)
            }
            VvcPictureHash::Checksum(v) => compare(
                &self.decoded,
                HashMethod::Checksum,
                &v,
                PictureHashValue::Checksum,
            ),
        });
        saved.iter().copied().chain(deferred)
    }
}

fn compare<T: Copy>(
    pic: &Reconstruction,
    method: HashMethod,
    values: &VvcComponents<T>,
    value: impl Fn(T) -> PictureHashValue,
) -> HashCheck {
    let expected = values.as_slice();
    if (expected.len() == 1) != (pic.chroma_format_idc == 0) {
        return HashCheck::Invalid(HashError::Components);
    }
    let actual = picture_hash(
        &pic.frame,
        pic.frame.luma.width,
        pic.frame.luma.height,
        pic.chroma_format_idc,
        pic.bit_depth,
        match method {
            HashMethod::Md5 => PictureHashMethod::Md5,
            HashMethod::Crc => PictureHashMethod::Crc,
            HashMethod::Checksum => PictureHashMethod::Checksum,
        },
    );
    if actual.components.len() != expected.len() {
        return HashCheck::Invalid(HashError::Components);
    }
    let matches = |i: usize| actual.components[i] == value(expected[i]);
    HashCheck::Compared {
        method,
        y: matches(0),
        chroma: (expected.len() == 3).then(|| [matches(1), matches(2)]),
    }
}
