//! H.274 §§8.6.2, 8.14.2, 8.17.2, 8.25.2, 8.31.2, 8.32.2 and 8.34.2. Independent declarations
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

impl VvcDisplayState<codec_h26x::VvcModalityInfo> {
    /// H.274 §8.34.2 excludes the VUI colour description for infrared
    /// and ultraviolet imagery. Partial coverage cannot authorize it.
    pub fn permits_vui_colour(self) -> bool {
        match self {
            Self::Signalled(info) => !info.ignores_vui_colour(),
            Self::Cancelled => true,
            Self::Unknown => false,
        }
    }

    pub fn colour_volume_status(
        self,
        nominal: crate::access::VvcColourVolumeStatus,
    ) -> crate::access::VvcColourVolumeStatus {
        use crate::access::VvcColourVolumeStatus;
        if nominal == VvcColourVolumeStatus::Applicable && !self.permits_vui_colour() {
            VvcColourVolumeStatus::Unknown
        } else {
            nominal
        }
    }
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VvcEncoderOptimizationOutput<T> {
    /// Released target picture.
    pub id: T,
    /// The declaring picture's AU, including a nested message carried
    /// in another PU. Partial coverage provides provenance only.
    pub source: VvcSeiSource<T>,
    /// Original syntax. A carried eoi_src_pic_flag concerns its own PU.
    pub state: VvcDisplayState<codec_h26x::VvcEncoderOptimizationInfo>,
    /// H.266 D.12.14, derived from the released picture's first slice or PH.
    pub pic_quant: i32,
    /// True only for positive evidence in this very PU. False makes no
    /// claim about whether the picture is interpolated.
    pub source_picture_indicated: bool,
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
