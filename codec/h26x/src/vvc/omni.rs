//! H.274 V4 §8.15 geometry carried by H.266 prefix SEI messages.
//! The decoder applying this information owns the cropped grid, chroma
//! format, stereo arrangement and previously persistent projection.
use super::prefix::{HALF_TURN, QUARTER_TURN, signed_in_range};
use std::sync::Arc;
use wire_codec::{BitCursor, FieldSpec, InspectLabel, WireCodecError, WireCodecResult, WireSchema};

// Dense code tables in §8.15. Values outside each table have no mapping.
macro_rules! geometry_codes {
    ($name:ident, $table:literal, $clause:literal, $($code:literal => $variant:ident),+ $(,)?) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, wire_codec::InspectLabel)]
        #[inspect(table = $table, spec = media_standards::H274_V4, clause = $clause)]
        #[repr(u8)]
        pub enum $name {
            $(#[inspect(value = $code)] $variant = $code,)+
        }

        impl TryFrom<u8> for $name {
            type Error = WireCodecError;
            fn try_from(code: u8) -> WireCodecResult<Self> {
                match code {
                    $($code => Ok(Self::$variant),)+
                    _ => Err(WireCodecError::InvalidData(concat!("invalid ", $table))),
                }
            }
        }

        impl From<$name> for u8 {
            fn from(value: $name) -> Self {
                value as Self
            }
        }
    }
}

mod cubemap;
mod packing;
mod signals;
pub use cubemap::*;
pub use packing::*;
pub(super) use signals::Omitted;
pub use signals::VvcOmnidirectionalKind;

#[derive(Clone, Copy, Debug, PartialEq, Eq, InspectLabel)]
#[inspect(table = "h274.omni_viewport_id", spec = media_standards::H274_V4, clause = "8.15.6.2")]
pub enum VvcOmniViewportId {
    #[inspect(value = 0)]
    DirectorsCut,
    #[inspect(value = 1)]
    MostViewed,
    #[inspect(range = 2..=511)]
    Application(u16),
    #[inspect(range = 512..=1023, status = reserved)]
    Reserved(u16),
}

impl TryFrom<u16> for VvcOmniViewportId {
    type Error = WireCodecError;
    fn try_from(id: u16) -> WireCodecResult<Self> {
        Ok(match id {
            0 => Self::DirectorsCut,
            1 => Self::MostViewed,
            2..=511 => Self::Application(id),
            512..=1023 => Self::Reserved(id),
            _ => return Err(WireCodecError::InvalidData("invalid omni_viewport_id")),
        })
    }
}

impl From<VvcOmniViewportId> for u16 {
    fn from(value: VvcOmniViewportId) -> Self {
        match value {
            VvcOmniViewportId::DirectorsCut => 0,
            VvcOmniViewportId::MostViewed => 1,
            VvcOmniViewportId::Application(id) | VvcOmniViewportId::Reserved(id) => id,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "omni_viewport", spec = media_standards::H274_V4,syntax = "8.15.6.1",semantics = "8.15.6.2")]
#[wire_transient(
    omni_viewport_cancel_flag,
    domain = Flag,
    doc = "Cancels previous recommendations, regardless of their ID."
)]
#[wire_transient(omni_viewport_cnt_minus1, domain = Numeric, doc = "Number of recommendations minus one.")]
pub struct VvcOmniViewport {
    /// Recommendation purpose. The identifier is present even on cancellation.
    #[wire(values = VvcOmniViewportId)]
    pub omni_viewport_id: VvcOmniViewportId,
    /// Absent on cancellation.
    #[wire(domain = Flag)]
    pub omni_viewport_persistence_flag: Option<bool>,
    /// One to sixteen recommendations in the order specified, empty on cancellation.
    #[wire(domain = Structure)]
    pub viewports: Box<[VvcViewportRegion]>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "viewport", spec = media_standards::H274_V4,syntax = "8.15.6.1",semantics = "8.15.6.2")]
pub struct VvcViewportRegion {
    /// Azimuth of the recommended viewport's centre.
    #[wire(domain = Numeric, unit = "2^-16 degree")]
    pub omni_viewport_azimuth_centre: i32,
    /// Elevation of the recommended viewport's centre.
    #[wire(domain = Numeric, unit = "2^-16 degree")]
    pub omni_viewport_elevation_centre: i32,
    /// Tilt relative to the global coordinates.
    #[wire(domain = Numeric, unit = "2^-16 degree")]
    pub omni_viewport_tilt_centre: i32,
    /// Recommended azimuth range.
    #[wire(domain = Numeric, unit = "2^-16 degree")]
    pub omni_viewport_hor_range: u32,
    /// Recommended elevation range.
    #[wire(domain = Numeric, unit = "2^-16 degree")]
    pub omni_viewport_ver_range: u32,
}

impl VvcOmniViewport {
    pub(super) fn decode(b: &mut impl BitCursor) -> WireCodecResult<Arc<Self>> {
        let f = Self::F;
        let omni_viewport_id = b.try_map_bits(f.omni_viewport_id, 10, |x| {
            VvcOmniViewportId::try_from(x as u16)
        })?;
        let mut viewports = Vec::new();
        let omni_viewport_persistence_flag = if b.bit(f.omni_viewport_cancel_flag)? {
            None
        } else {
            let persistent = b.bit(f.omni_viewport_persistence_flag)?;
            let last = b.u8_bits(f.omni_viewport_cnt_minus1, 4)?;
            for i in 0..=last {
                viewports.push(b.scope_indexed(
                    f.viewports,
                    i.into(),
                    VvcViewportRegion::decode,
                )?);
            }
            Some(persistent)
        };
        Ok(Arc::new(Self {
            omni_viewport_id,
            omni_viewport_persistence_flag,
            viewports: viewports.into_boxed_slice(),
        }))
    }

    pub(super) fn detail_bytes(&self) -> usize {
        arc_bytes(self, &self.viewports)
    }
}

impl VvcViewportRegion {
    fn decode(b: &mut impl BitCursor) -> WireCodecResult<Self> {
        let f = Self::F;
        Ok(Self {
            omni_viewport_azimuth_centre: signed_in_range(
                b,
                f.omni_viewport_azimuth_centre,
                -HALF_TURN..=HALF_TURN - 1,
            )?,
            omni_viewport_elevation_centre: signed_in_range(
                b,
                f.omni_viewport_elevation_centre,
                -QUARTER_TURN..=QUARTER_TURN,
            )?,
            omni_viewport_tilt_centre: signed_in_range(
                b,
                f.omni_viewport_tilt_centre,
                -HALF_TURN..=HALF_TURN - 1,
            )?,
            omni_viewport_hor_range: positive(
                b,
                f.omni_viewport_hor_range,
                (2 * HALF_TURN) as u32,
            )?,
            omni_viewport_ver_range: positive(b, f.omni_viewport_ver_range, HALF_TURN as u32)?,
        })
    }
}

fn positive(b: &mut impl BitCursor, field: FieldSpec, max: u32) -> WireCodecResult<u32> {
    b.try_map_bits(field, 32, |value| {
        (1..=max)
            .contains(&(value as u32))
            .then_some(value as u32)
            .ok_or(WireCodecError::InvalidData(
                "omnidirectional SEI value out of range",
            ))
    })
}

fn arc_bytes<T, U>(info: &T, entries: &[U]) -> usize {
    2 * size_of::<usize>() + size_of_val(info) + size_of_val(entries)
}
