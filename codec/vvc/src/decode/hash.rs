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

impl PictureHashes {
    // A complete matching DPH can prove a result whose chroma edge
    // flags are unavailable. A good method must not hide a second
    // failed comparison, component-count error or declaration conflict.
    fn require_chroma(checks: Box<[HashCheck]>) -> Result<Self, DecodeError> {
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
        Ok(Self::Verified(checks))
    }
}

#[test]
fn proof_requires_at_least_one_complete_method_and_no_failed_method() {
    let md5 = HashCheck::Compared {
        method: HashMethod::Md5,
        y: true,
        chroma: Some([true, true]),
    };
    let unknown = HashCheck::Unsupported { hash_type: u8::MAX };
    assert!(matches!(
        PictureHashes::require_chroma(Box::new([])),
        Err(DecodeError::Unsupported(UNVERIFIED_BDPCM))
    ));
    assert!(matches!(
        PictureHashes::require_chroma(Box::new([unknown])),
        Err(DecodeError::UnverifiedChroma(_))
    ));
    assert!(matches!(
        PictureHashes::require_chroma(Box::new([md5, unknown])),
        Ok(PictureHashes::Verified(checks)) if *checks == [md5, unknown]
    ));
    for invalid in [
        HashCheck::Invalid(HashError::Components),
        HashCheck::Invalid(HashError::Conflicting),
        HashCheck::Compared {
            method: HashMethod::Crc,
            y: true,
            chroma: None,
        },
        HashCheck::Compared {
            method: HashMethod::Crc,
            y: false,
            chroma: Some([true, true]),
        },
        HashCheck::Compared {
            method: HashMethod::Crc,
            y: true,
            chroma: Some([false, true]),
        },
        HashCheck::Compared {
            method: HashMethod::Crc,
            y: true,
            chroma: Some([true, false]),
        },
    ] {
        for checks in [[md5, invalid], [invalid, md5]] {
            assert!(matches!(
                PictureHashes::require_chroma(Box::new(checks)),
                Err(DecodeError::UnverifiedChroma(actual)) if *actual == checks
            ));
        }
    }
}

impl Picture {
    pub(super) fn verify_chroma(&mut self) -> Result<(), DecodeError> {
        self.hashes = PictureHashes::require_chroma(self.hash_checks().collect())?;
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
