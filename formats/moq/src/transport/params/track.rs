//! Relay-visible Track Properties (§§3.7, 8.4, 10). The raw pairs stay
//! with the message so unknown values and the precise immutable bytes survive.
use std::time::Duration;

use wire_codec::{ByteCursor, ByteReader, InspectValues};

use crate::{
    errors::{MoqFormatError, MoqFormatResult},
    primitives::PublisherPriority,
    transport::kvp::{
        PropertyType, RawKeyValuePair, RawParamValue, decode_key_value_pairs, decode_value,
        is_grease,
    },
};

use super::GroupOrder;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct TrackPropertySummary {
    /// A track-level failure (§12.1), never a connection-level decoding error.
    pub malformed: bool,
    pub object_delivery_timeout: Option<Duration>,
    pub subgroup_delivery_timeout: Option<Duration>,
    pub max_cache_duration: Option<Duration>,
    pub default_publisher_priority: PublisherPriority,
    pub default_group_order: GroupOrder,
    pub dynamic_groups: bool,
    /// Excludes greasing identifiers. A receiver lacking support for any
    /// listed property must reject or cancel the affected request (§3.7).
    pub mandatory_types: Vec<u64>,
}

impl TrackPropertySummary {
    pub const OBJECT_DELIVERY_TIMEOUT: u64 = 0x02;
    pub const MAX_CACHE_DURATION: u64 = 0x04;
    pub const SUBGROUP_DELIVERY_TIMEOUT: u64 = 0x06;
    pub const IMMUTABLE_PROPERTIES: u64 = 0x0B;
    pub const DEFAULT_PUBLISHER_PRIORITY: u64 = 0x0E;
    pub const DEFAULT_PUBLISHER_GROUP_ORDER: u64 = 0x22;
    pub const DYNAMIC_GROUPS: u64 = 0x30;
    pub const PRIOR_GROUP_ID_GAP: u64 = 0x3C;
    pub const PRIOR_OBJECT_ID_GAP: u64 = 0x3E;
    const MANDATORY: std::ops::RangeInclusive<u64> = 0x4000..=0x7fff;

    pub fn is_mandatory(key: u64) -> bool {
        Self::MANDATORY.contains(&key) && !is_grease(key)
    }

    /// Validate connection-level constraints on the field that carries the
    /// offending value. Only the request owner can act on track-local errors.
    pub(crate) fn decode<C: ByteCursor>(c: &mut C) -> MoqFormatResult<Vec<RawKeyValuePair>> {
        decode_key_value_pairs(
            c,
            "track_properties",
            Some(PropertyType::TABLE),
            |c, key, len| {
                if let (Self::IMMUTABLE_PROPERTIES, Some(len)) = (key, len) {
                    let (raw, _) = c.sub_bytes_with_raw(
                        RawKeyValuePair::F.value,
                        len,
                        Self::decode_immutable,
                    )?;
                    return RawKeyValuePair::odd(key, raw);
                }
                Self::read_value(c, key, len)
            },
        )
    }

    fn read_value<C: ByteCursor>(
        c: &mut C,
        key: u64,
        len: Option<usize>,
    ) -> MoqFormatResult<RawKeyValuePair> {
        decode_value(c, key, len, |pair| {
            if let RawParamValue::VarInt(n) = pair.value {
                Self::default().apply_numeric(key, n)?;
            }
            Ok(pair)
        })
    }

    // A nested wrapper must never invoke this parser recursively. A bad
    // KVP boundary marks the track malformed (§10.7), whereas a decoded
    // numeric value outside its permitted range is fatal (§§10.4–10.6).
    fn decode_immutable<C: ByteCursor>(c: &mut C) -> MoqFormatResult<Option<Vec<RawKeyValuePair>>> {
        match decode_key_value_pairs(
            c,
            "immutable.track_properties",
            Some(PropertyType::TABLE),
            Self::read_value,
        ) {
            Ok(nested) => Ok(Some(nested)),
            Err(error @ MoqFormatError::KeyValueFormatting(_)) => Err(error),
            Err(_) => {
                if c.has_remaining() {
                    c.remaining_bytes(RawKeyValuePair::F.value);
                }
                Ok(None)
            }
        }
    }

    pub fn parse(properties: &[RawKeyValuePair]) -> MoqFormatResult<Self> {
        let mut summary = Self::default();
        let mut seen = 0u64;
        summary.extend(properties, &mut seen, false)?;
        Ok(summary)
    }

    fn extend(
        &mut self,
        pairs: &[RawKeyValuePair],
        seen: &mut u64,
        immutable: bool,
    ) -> MoqFormatResult<()> {
        for pair in pairs {
            pair.validate()?;
            let key = pair.key;
            if immutable && key == Self::IMMUTABLE_PROPERTIES {
                self.malformed = true;
                continue;
            }
            match key {
                Self::OBJECT_DELIVERY_TIMEOUT
                | Self::MAX_CACHE_DURATION
                | Self::SUBGROUP_DELIVERY_TIMEOUT
                | Self::DEFAULT_PUBLISHER_PRIORITY
                | Self::DEFAULT_PUBLISHER_GROUP_ORDER
                | Self::DYNAMIC_GROUPS
                | Self::IMMUTABLE_PROPERTIES => {
                    let mask = 1u64 << key;
                    if *seen & mask != 0 {
                        self.malformed = true;
                    }
                    *seen |= mask;
                }
                Self::PRIOR_GROUP_ID_GAP | Self::PRIOR_OBJECT_ID_GAP => {
                    self.malformed = true;
                    continue;
                }
                _ => {
                    if Self::is_mandatory(key) {
                        self.mandatory_types.push(key);
                    }
                    continue;
                }
            }
            if let RawParamValue::Bytes(ref bytes) = pair.value {
                let mut reader = ByteReader::new(bytes.clone());
                match Self::decode_immutable(&mut reader)? {
                    Some(nested) => self.extend(&nested, seen, true)?,
                    None => self.malformed = true,
                }
                continue;
            }
            let RawParamValue::VarInt(n) = pair.value else {
                unreachable!()
            };
            self.apply_numeric(key, n)?;
        }
        Ok(())
    }

    fn apply_numeric(&mut self, key: u64, n: u64) -> MoqFormatResult<()> {
        let invalid =
            || MoqFormatError::KeyValueFormatting(format!("invalid track property {key:#x}"));
        match key {
            Self::OBJECT_DELIVERY_TIMEOUT => {
                self.object_delivery_timeout = Some(Duration::from_millis(n))
            }
            Self::SUBGROUP_DELIVERY_TIMEOUT => {
                self.subgroup_delivery_timeout = Some(Duration::from_millis(n))
            }
            Self::MAX_CACHE_DURATION => self.max_cache_duration = Some(Duration::from_millis(n)),
            Self::DEFAULT_PUBLISHER_PRIORITY => {
                self.default_publisher_priority =
                    PublisherPriority(u8::try_from(n).map_err(|_| invalid())?)
            }
            Self::DEFAULT_PUBLISHER_GROUP_ORDER => {
                self.default_group_order =
                    GroupOrder::try_from(u8::try_from(n).map_err(|_| invalid())?)
                        .map_err(|_| invalid())?
            }
            Self::DYNAMIC_GROUPS => {
                self.dynamic_groups = match n {
                    0 => false,
                    1 => true,
                    _ => return Err(invalid()),
                }
            }
            _ => {}
        }
        Ok(())
    }
}
