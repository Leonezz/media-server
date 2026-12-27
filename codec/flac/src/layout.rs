//! RFC 9639 §8.6.2 speaker mask and §9.1.3 default channel order.
use crate::{AudioFormat, FlacError};
use wire_codec::InspectLabel;

/// Original mask, including unrecognized bits for exact inspection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ChannelMask(u32);

impl ChannelMask {
    pub(crate) const fn from_bits(bits: u32) -> Self {
        Self(bits)
    }
    pub const fn bits(self) -> u32 {
        self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, InspectLabel)]
pub enum Speaker {
    /// One channel with no explicit mask.
    Mono,
    /// An explicit mask left this channel unmapped.
    Unassigned,
    FrontLeft,
    FrontRight,
    FrontCenter,
    Lfe,
    BackLeft,
    BackRight,
    FrontLeftOfCenter,
    FrontRightOfCenter,
    BackCenter,
    SideLeft,
    SideRight,
    TopCenter,
    TopFrontLeft,
    TopFrontCenter,
    TopFrontRight,
    TopBackLeft,
    TopBackCenter,
    TopBackRight,
}

use Speaker::*;

// Bit index and interleaving order in RFC 9639 Table 8.
const MASK_ORDER: [Speaker; 18] = [
    FrontLeft,
    FrontRight,
    FrontCenter,
    Lfe,
    BackLeft,
    BackRight,
    FrontLeftOfCenter,
    FrontRightOfCenter,
    BackCenter,
    SideLeft,
    SideRight,
    TopCenter,
    TopFrontLeft,
    TopFrontCenter,
    TopFrontRight,
    TopBackLeft,
    TopBackCenter,
    TopBackRight,
];

// The mask need not cover every recorded channel. In particular, a
// zero mask declares all channels unassigned and differs from no mask.
impl AudioFormat {
    pub fn channel_layout(self, mask: Option<ChannelMask>) -> Result<Vec<Speaker>, FlacError> {
        let channels = self.channels();
        if let Some(ChannelMask(bits)) = mask {
            let unknown = bits & !((1u32 << MASK_ORDER.len()) - 1);
            if unknown != 0 {
                return Err(FlacError::MaskUnknown(unknown));
            }
            if bits.count_ones() > u32::from(channels) {
                return Err(FlacError::MaskChannels { channels, bits });
            }
            let mut order = Vec::with_capacity(usize::from(channels));
            for (i, speaker) in MASK_ORDER.iter().enumerate() {
                if bits & (1 << i) != 0 {
                    order.push(*speaker)
                }
            }
            order.resize(usize::from(channels), Unassigned);
            return Ok(order);
        }
        // Each row of Table 16 refers to the original output channels,
        // regardless of the decorrelation chosen for a particular frame.
        Ok(match channels {
            1 => vec![Mono],
            2 => vec![FrontLeft, FrontRight],
            3 => vec![FrontLeft, FrontRight, FrontCenter],
            4 => vec![FrontLeft, FrontRight, BackLeft, BackRight],
            5 => vec![FrontLeft, FrontRight, FrontCenter, BackLeft, BackRight],
            6 => vec![FrontLeft, FrontRight, FrontCenter, Lfe, BackLeft, BackRight],
            7 => vec![
                FrontLeft,
                FrontRight,
                FrontCenter,
                Lfe,
                BackCenter,
                SideLeft,
                SideRight,
            ],
            8 => vec![
                FrontLeft,
                FrontRight,
                FrontCenter,
                Lfe,
                BackLeft,
                BackRight,
                SideLeft,
                SideRight,
            ],
            _ => unreachable!("STREAMINFO carries a three-bit channel count minus one"),
        })
    }
}
