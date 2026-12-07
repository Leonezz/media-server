use tokio_util::either::Either;

use super::{AccessUnit, AccessUnitFragment, AccessUnitSection};

impl AccessUnit {
    #[inline]
    pub fn encoded_len(&self) -> usize {
        self.body.len()
    }
}

impl AccessUnitFragment {
    #[inline]
    pub fn encoded_len(&self) -> usize {
        self.body.len()
    }
}

impl AccessUnitSection {
    pub fn encoded_len(&self) -> usize {
        match &self.access_units_or_fragment {
            Either::Left(aus) => aus.iter().map(|au| au.encoded_len()).sum(),
            Either::Right(frag) => frag.encoded_len(),
        }
    }
}
