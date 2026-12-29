//! H.274 §§8.17.2 and 8.25.2. An orientation and an aspect ratio
//! are independent recommendations for the released picture.
use super::VvcSeiSource;
use codec_h26x::VvcDisplayUpdate;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VvcDisplayState<S> {
    /// Complete syntax, including reserved bits or unspecified SAR. A
    /// signalled unknown SAR does not mean cancellation or square samples.
    Signalled(S),
    /// Ends a prior declaration. Reported on the cancelling picture only.
    Cancelled,
    /// A subpicture update precludes a whole-picture interpretation until
    /// a complete declaration or a new CLVS. The source is for tracing only.
    Unknown,
}

impl<S> VvcDisplayState<S> {
    pub(super) fn capture(
        (nal, offset, update): (usize, u32, Option<VvcDisplayUpdate<S>>),
    ) -> (usize, u32, Self) {
        let state = match update {
            Some(VvcDisplayUpdate::Signalled(value)) => Self::Signalled(value),
            Some(VvcDisplayUpdate::Cancelled) => Self::Cancelled,
            None => Self::Unknown,
        };
        (nal, offset, state)
    }

    pub(super) fn persists(self, flag: impl FnOnce(S) -> bool) -> bool {
        match self {
            Self::Signalled(value) => flag(value),
            Self::Cancelled => false,
            Self::Unknown => true,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VvcDisplayOutput<T, S> {
    /// Picture actually released, possibly long after the declaration.
    pub id: T,
    /// Original target picture and local syntax in its complete AU.
    pub source: VvcSeiSource<T>,
    pub state: VvcDisplayState<S>,
}
