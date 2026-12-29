//! H.274 §§8.6.2, 8.14.2, 8.17.2, 8.25.2 and 8.32.2. Independent declarations
//! for pictures released in output order.
use super::VvcSeiSource;
use codec_h26x::VvcDisplayUpdate;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VvcDisplayState<S> {
    /// Complete syntax, including reserved bits or unspecified SAR. A
    /// signalled unknown SAR does not mean cancellation or square samples.
    Signalled(S),
    /// Ends a prior declaration. Reported on the cancelling picture only.
    Cancelled,
    /// Partial coverage, uncertain CCV eligibility or excluded source
    /// timing prevents a whole-picture claim. The source is for tracing only.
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

/// H.274 §8.6.2. The original declaration and its effective temporal
/// position are distinct when a picture inherits an arrangement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VvcFramePackingOutput<T> {
    /// Released target picture in the selected bitstream.
    pub id: T,
    /// Original target picture and local syntax in its complete AU.
    pub source: VvcSeiSource<T>,
    /// Original syntax for signalled arrangements. In particular the
    /// current-frame flag always describes the source, even on repeats.
    pub state: VvcDisplayState<codec_h26x::VvcFramePacking>,
    /// Effective constituent for a whole frame in temporal interleaving.
    /// Absent for spatial arrangements, fields and indeterminate updates.
    pub constituent: Option<codec_h26x::VvcConstituentFrame>,
    /// Only for frame 1 when an immediately preceding frame 0 with the
    /// same application ID and view interpretation was released in this
    /// layer and CLVS. The first observed frame 1 can be unpaired.
    pub paired_with_previous: Option<T>,
}
