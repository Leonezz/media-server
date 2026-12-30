//! MOQT §9.19.9 Location filters. The end group is stored as an absolute
//! coordinate, then delta-encoded exactly once at the wire boundary.
use bytes::Buf;
use serde::{Deserialize, Serialize};
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, InspectLabel, StructSchema, WireDecode, WireEncode,
    WireInspect, WireSchema,
};

use crate::{
    errors::{MoqFormatError, MoqFormatResult},
    primitives::{GroupId, Location, ObjectId},
};

use super::ParameterType;

/// An absent GROUP_ORDER in a subscription uses the publisher's preference.
/// FETCH instead defaults to ascending order. Zero is never a wire value.
#[derive(
    Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, InspectLabel,
)]
#[inspect(table = "moqt.group_order", spec = media_standards::MOQT_23, clause = "9.19.8")]
#[repr(u8)]
pub enum GroupOrder {
    #[default]
    Ascending = 0x01,
    Descending = 0x02,
}

impl TryFrom<u8> for GroupOrder {
    type Error = MoqFormatError;
    fn try_from(value: u8) -> MoqFormatResult<Self> {
        match value {
            x if x == Self::Ascending as u8 => Ok(Self::Ascending),
            x if x == Self::Descending as u8 => Ok(Self::Descending),
            _ => Err(MoqFormatError::InvalidParameter(
                ParameterType::GroupOrder as u64,
            )),
        }
    }
}

impl From<GroupOrder> for u8 {
    fn from(order: GroupOrder) -> Self {
        order as u8
    }
}

wire_codec::value_table! {
    LocationFilterType, "moqt.23.location_filter", media_standards::MOQT_23, "9.19.9",
    [
        (Exact(LocationFilter::NONE), Assigned, "None", "No location restriction."),
        (Exact(LocationFilter::RELATIVE_START), Assigned, "Relative Start", "Start a specified number of groups before the next group."),
        (Exact(LocationFilter::ABSOLUTE_START), Assigned, "Absolute Start", "Start at the specified location."),
        (Exact(LocationFilter::ABSOLUTE_GROUP_RANGE), Assigned, "Absolute Group Range", "From the specified location through the indicated group."),
        (Exact(LocationFilter::ABSOLUTE_RANGE), Assigned, "Absolute Range", "Range between two specified locations."),
        (Exact(LocationFilter::NEXT_OBJECT), Assigned, "Next Object", "Start at the next object."),
    ]
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, WireSchema)]
#[wire(name = "location_filter", spec = media_standards::MOQT_23, syntax = "9.19.9")]
#[wire_transient(
    filter_type,
    values = LocationFilterType,
    hex,
    doc = "Discriminator selecting the following location fields."
)]
#[wire_scope(start, syntax = "8.2", doc = "Inclusive absolute start location.")]
#[wire_transient(end_group_delta, domain = Numeric, doc = "End group minus the absolute start group.")]
pub enum LocationFilter {
    #[default]
    None,
    RelativeStart {
        groups: u64,
    },
    AbsoluteStart {
        start: Location,
    },
    AbsoluteGroupRange {
        start: Location,
        end_group: GroupId,
    },
    AbsoluteRange {
        start: Location,
        end: Location,
    },
    NextObject,
}

#[derive(WireSchema)]
#[wire(name = "relative_start", spec = media_standards::MOQT_23, syntax = "9.19.9")]
struct RelativeStart {
    /// Number of groups before the next group, one for the current group.
    #[wire(domain = Numeric, name = "start_group")]
    groups: u64,
}

impl LocationFilter {
    const NONE: u64 = 0x00;
    const RELATIVE_START: u64 = 0x01;
    const ABSOLUTE_START: u64 = 0x02;
    const ABSOLUTE_GROUP_RANGE: u64 = 0x03;
    const ABSOLUTE_RANGE: u64 = 0x04;
    const NEXT_OBJECT: u64 = 0x05;

    pub const fn is_relative(self) -> bool {
        matches!(self, Self::RelativeStart { .. } | Self::NextObject)
    }

    const fn kind(self) -> u64 {
        match self {
            Self::None => Self::NONE,
            Self::RelativeStart { .. } => Self::RELATIVE_START,
            Self::AbsoluteStart { .. } => Self::ABSOLUTE_START,
            Self::AbsoluteGroupRange { .. } => Self::ABSOLUTE_GROUP_RANGE,
            Self::AbsoluteRange { .. } => Self::ABSOLUTE_RANGE,
            Self::NextObject => Self::NEXT_OBJECT,
        }
    }
}

impl WireInspect for LocationFilter {
    type Error = MoqFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> MoqFormatResult<Self> {
        let f = Self::F;
        let kind = c.try_map_vi64(f.filter_type, |raw| {
            if raw > Self::NEXT_OBJECT {
                return Err(MoqFormatError::InvalidParameter(
                    ParameterType::LocationFilter as u64,
                ));
            }
            Ok(raw)
        })?;
        match kind {
            Self::NONE => Ok(Self::None),
            Self::NEXT_OBJECT => Ok(Self::NextObject),
            Self::RELATIVE_START => {
                let RelativeStart { groups } = RelativeStart {
                    groups: c.vi64(RelativeStart::F.groups)?,
                };
                Ok(Self::RelativeStart { groups })
            }
            _ => {
                let start = c.scope(f.start, Location::decode_wire)?;
                if kind == Self::ABSOLUTE_START {
                    return Ok(Self::AbsoluteStart { start });
                }
                let base = start.group.0;
                let end_group = GroupId(c.try_map_vi64(f.end_group_delta, |delta| {
                    base.checked_add(delta)
                        .ok_or(MoqFormatError::DeltaEncodingOverflow { base, delta })
                })?);
                if kind == Self::ABSOLUTE_GROUP_RANGE {
                    return Ok(Self::AbsoluteGroupRange { start, end_group });
                }
                let end = Location {
                    group: end_group,
                    object: ObjectId(c.vi64(Location::F.object)?),
                };
                Ok(Self::AbsoluteRange { start, end })
            }
        }
    }
}

impl WireDecode for LocationFilter {
    type Error = MoqFormatError;
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> MoqFormatResult<Self> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for LocationFilter {
    type Error = MoqFormatError;
    fn encode(&self, writer: &mut ByteWriter<'_>) -> MoqFormatResult<()> {
        writer.transaction(|w| {
            w.write_vi64(self.kind());
            match *self {
                Self::None | Self::NextObject => {}
                Self::RelativeStart { groups } => w.write_vi64(groups),
                Self::AbsoluteStart { start } => start.encode(w)?,
                Self::AbsoluteGroupRange { start, end_group }
                | Self::AbsoluteRange {
                    start,
                    end:
                        Location {
                            group: end_group, ..
                        },
                } => {
                    let delta = end_group.0.checked_sub(start.group.0).ok_or(
                        MoqFormatError::InvalidParameter(ParameterType::LocationFilter as u64),
                    )?;
                    start.encode(w)?;
                    w.write_vi64(delta);
                    if let Self::AbsoluteRange { end, .. } = self {
                        w.write_vi64(end.object.0);
                    }
                }
            }
            Ok(())
        })
    }
}
