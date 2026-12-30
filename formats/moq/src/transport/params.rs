//! MOQT draft-23 §9.19 parameters. Only SETUP options, properties and
//! REQUEST_ERROR details use parity-based KVP values. A message parameter
//! instead carries the exact type registered for its absolute code.
mod filter;
mod range;
mod setup;
mod token;
mod track;

use std::time::Duration;

use wire_codec::{
    ByteCursor, ByteWriter, FieldSpec, InspectLabel, SyntaxValue, WireCodecError, WireEncode,
    WireInspect, WireSchema,
};

use crate::{
    errors::{MoqFormatError, MoqFormatResult},
    primitives::{Location, RequestId, SubscriberPriority, TrackNamespace},
    transport::messages::{
        MSG_FETCH, MSG_PUBLISH, MSG_PUBLISH_NAMESPACE, MSG_PUBLISH_STATE_NOTIFY, MSG_REQUEST_OK,
        MSG_REQUEST_UPDATE, MSG_SUBSCRIBE, MSG_SUBSCRIBE_NAMESPACE, MSG_SUBSCRIBE_OK,
        MSG_SUBSCRIBE_TRACKS, MSG_TRACK_STATUS,
    },
};

pub use filter::{GroupOrder, LocationFilter};
pub use range::{FilterRange, RangeFilter};
pub use setup::SetupOption;
pub use token::AuthToken;
pub use track::TrackPropertySummary;

pub(crate) fn duration_ms(d: Duration, field: &'static str) -> MoqFormatResult<u64> {
    u64::try_from(d.as_nanos().div_ceil(1_000_000)).map_err(|_| MoqFormatError::InvalidField(field))
}

// One registry drives the value-bearing enum, the discriminator and the
// inspection table. Every code needs a scope policy and a concrete codec.
macro_rules! parameters {
    ($($(#[$attr:meta])* $name:ident($ty:ty) = $code:tt,)*) => {
        #[derive(Debug, Clone, PartialEq, Eq)]
        pub enum MessageParameter {
            $($name($ty),)*
        }

        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, InspectLabel)]
        #[inspect(rename_all = "SCREAMING_SNAKE_CASE", table = "moqt.message_parameter",
                  spec = media_standards::MOQT_23, clause = "16.7")]
        #[repr(u64)]
        pub enum ParameterType {
            $($(#[$attr])* $name = $code,)*
        }

        impl TryFrom<u64> for ParameterType {
            type Error = MoqFormatError;
            fn try_from(key: u64) -> MoqFormatResult<Self> {
                match key {
                    $($code => Ok(Self::$name),)*
                    other => Err(MoqFormatError::InvalidParameter(other)),
                }
            }
        }

        impl MessageParameter {
            pub const fn parameter_type(&self) -> ParameterType {
                match self {
                    $(Self::$name(_) => ParameterType::$name,)*
                }
            }
        }
    }
}

parameters! {
    ObjectDeliveryTimeout(Duration) = 0x02,
    AuthorizationToken(AuthToken) = 0x03,
    RendezvousTimeout(Duration) = 0x04,
    SubgroupDeliveryTimeout(Duration) = 0x06,
    Expires(Duration) = 0x08,
    LargestObject(Location) = 0x09,
    FillTimeout(Duration) = 0x0A,
    Paused(bool) = 0x11,
    SubscriberPriority(SubscriberPriority) = 0x20,
    LocationFilter(LocationFilter) = 0x21,
    GroupOrder(GroupOrder) = 0x22,
    FillParameters(Vec<MessageParameter>) = 0x23,
    SubgroupFilter(Option<RangeFilter>) = 0x25,
    #[inspect(label = "OBJECTID_FILTER")]
    ObjectIdFilter(Option<RangeFilter>) = 0x26,
    PriorityFilter(Option<RangeFilter>) = 0x27,
    ObjectPropertyFilter(Option<RangeFilter>) = 0x28,
    TrackPropertyFilter(Option<RangeFilter>) = 0x29,
    NewGroupRequest(u64) = 0x32,
    TrackNamespacePrefix(TrackNamespace) = 0x34,
    IncludeProperties(bool) = 0x35,
    SubscribeTracksId(RequestId) = 0x36,
}

impl From<ParameterType> for u64 {
    fn from(value: ParameterType) -> Self {
        value as u64
    }
}

impl ParameterType {
    fn repeatable(self) -> bool {
        matches!(
            self,
            Self::AuthorizationToken
                | Self::SubgroupFilter
                | Self::ObjectIdFilter
                | Self::PriorityFilter
                | Self::ObjectPropertyFilter
                | Self::TrackPropertyFilter
        )
    }

    fn allowed_in(self, message: u64) -> bool {
        use ParameterType::*;
        match self {
            ObjectDeliveryTimeout | SubgroupDeliveryTimeout => matches!(
                message,
                MSG_SUBSCRIBE | MSG_PUBLISH | MSG_SUBSCRIBE_TRACKS | MSG_REQUEST_UPDATE
            ),
            AuthorizationToken => matches!(
                message,
                MSG_SUBSCRIBE
                    | MSG_PUBLISH
                    | MSG_REQUEST_UPDATE
                    | MSG_SUBSCRIBE_NAMESPACE
                    | MSG_SUBSCRIBE_TRACKS
                    | MSG_PUBLISH_NAMESPACE
                    | MSG_TRACK_STATUS
                    | MSG_FETCH
            ),
            RendezvousTimeout => message == MSG_SUBSCRIBE,
            Expires => matches!(message, MSG_PUBLISH | MSG_SUBSCRIBE_OK | MSG_REQUEST_OK),
            LargestObject => matches!(
                message,
                MSG_SUBSCRIBE_OK | MSG_PUBLISH | MSG_REQUEST_OK | MSG_PUBLISH_STATE_NOTIFY
            ),
            FillTimeout => message == MSG_FETCH,
            Paused => matches!(
                message,
                MSG_SUBSCRIBE
                    | MSG_REQUEST_UPDATE
                    | MSG_PUBLISH
                    | MSG_SUBSCRIBE_TRACKS
                    | MSG_PUBLISH_STATE_NOTIFY
            ),
            SubscriberPriority => matches!(
                message,
                MSG_SUBSCRIBE | MSG_PUBLISH | MSG_SUBSCRIBE_TRACKS | MSG_FETCH | MSG_REQUEST_UPDATE
            ),
            LocationFilter => matches!(
                message,
                MSG_SUBSCRIBE
                    | MSG_PUBLISH
                    | MSG_SUBSCRIBE_TRACKS
                    | MSG_FETCH
                    | MSG_REQUEST_UPDATE
                    | MSG_PUBLISH_STATE_NOTIFY
            ),
            GroupOrder => matches!(
                message,
                MSG_SUBSCRIBE | MSG_PUBLISH | MSG_SUBSCRIBE_TRACKS | MSG_FETCH
            ),
            FillParameters => matches!(
                message,
                MSG_SUBSCRIBE | MSG_SUBSCRIBE_TRACKS | MSG_PUBLISH | MSG_REQUEST_UPDATE
            ),
            SubgroupFilter | ObjectIdFilter | PriorityFilter | ObjectPropertyFilter => matches!(
                message,
                MSG_SUBSCRIBE | MSG_FETCH | MSG_SUBSCRIBE_TRACKS | MSG_REQUEST_UPDATE
            ),
            TrackPropertyFilter => matches!(message, MSG_SUBSCRIBE_TRACKS | MSG_REQUEST_UPDATE),
            NewGroupRequest => matches!(message, MSG_SUBSCRIBE | MSG_REQUEST_UPDATE),
            TrackNamespacePrefix => message == MSG_REQUEST_UPDATE,
            IncludeProperties => matches!(
                message,
                MSG_SUBSCRIBE | MSG_TRACK_STATUS | MSG_FETCH | MSG_SUBSCRIBE_TRACKS
            ),
            SubscribeTracksId => message == MSG_PUBLISH,
        }
    }

    fn allowed_in_fill(self) -> bool {
        matches!(
            self,
            Self::FillTimeout
                | Self::SubscriberPriority
                | Self::LocationFilter
                | Self::GroupOrder
                | Self::SubgroupFilter
                | Self::ObjectIdFilter
                | Self::PriorityFilter
                | Self::ObjectPropertyFilter
        )
    }

    /// Apply the request binding in addition to the broad REQUEST_UPDATE
    /// grammar. The binding is known only to the stream owner.
    pub(crate) fn allowed_in_update(self, request: u64) -> bool {
        use ParameterType::*;
        match request {
            MSG_SUBSCRIBE | MSG_PUBLISH => matches!(
                self,
                ObjectDeliveryTimeout
                    | AuthorizationToken
                    | SubgroupDeliveryTimeout
                    | Paused
                    | SubscriberPriority
                    | LocationFilter
                    | FillParameters
                    | SubgroupFilter
                    | ObjectIdFilter
                    | PriorityFilter
                    | ObjectPropertyFilter
                    | NewGroupRequest
            ),
            MSG_FETCH => matches!(self, AuthorizationToken | SubscriberPriority),
            MSG_PUBLISH_NAMESPACE => self == AuthorizationToken,
            MSG_SUBSCRIBE_NAMESPACE => matches!(self, AuthorizationToken | TrackNamespacePrefix),
            MSG_SUBSCRIBE_TRACKS => matches!(
                self,
                AuthorizationToken | Paused | TrackPropertyFilter | TrackNamespacePrefix
            ),
            _ => false,
        }
    }
}

#[derive(Clone, Copy)]
enum Scope {
    Message(u64),
    Fill,
}

impl Scope {
    fn check(self, kind: ParameterType, duplicate: bool) -> MoqFormatResult<()> {
        // Validate before decoding a value: FILL_PARAMETERS cannot recursively
        // nest, and there is no generic length to skip an unknown parameter.
        let allowed = match self {
            Self::Message(message) => kind.allowed_in(message),
            Self::Fill => kind.allowed_in_fill(),
        };
        if !allowed || (duplicate && !kind.repeatable()) {
            return Err(MoqFormatError::InvalidParameter(kind.into()));
        }
        Ok(())
    }
}

#[derive(WireSchema)]
#[wire(name = "message_parameter", spec = media_standards::MOQT_23, syntax = "9.19")]
#[wire_transient(count, domain = Numeric, doc = "Number of parameters in this independent scope.")]
#[wire_scope(parameter, doc = "A delta-encoded parameter type and its typed value.")]
#[wire_transient(
    type_delta,
    domain = Numeric,
    hex,
    doc = "Parameter type relative to the preceding type."
)]
#[wire_computed(parameter_type, values = ParameterType, hex, doc = "Absolute type resolved in this scope.")]
#[wire_transient(
    length,
    domain = Numeric,
    unit = "bytes",
    doc = "Length for tokens and range filters only."
)]
struct ParameterEntry {
    /// Parameter value decoded using the resolved type and the scope of the enclosing message.
    #[wire(domain = Contextual)]
    value: MessageParameter,
}

impl MessageParameter {
    pub(crate) fn encode_list(
        parameters: &[Self],
        message: u64,
        w: &mut ByteWriter<'_>,
    ) -> MoqFormatResult<()> {
        Self::encode_scope(parameters, Scope::Message(message), w)
    }

    fn encode_scope(
        parameters: &[Self],
        scope: Scope,
        w: &mut ByteWriter<'_>,
    ) -> MoqFormatResult<()> {
        let mut ordered: Vec<_> = parameters.iter().collect();
        ordered.sort_by_key(|p| p.parameter_type() as u64);
        let mut previous = 0;
        w.write_vi64(ordered.len() as u64);
        for parameter in ordered {
            let kind = parameter.parameter_type();
            let key = u64::from(kind);
            scope.check(kind, key == previous)?;
            w.write_vi64(key - previous);
            previous = key;
            match parameter {
                Self::ObjectDeliveryTimeout(d)
                | Self::SubgroupDeliveryTimeout(d)
                | Self::FillTimeout(d)
                | Self::RendezvousTimeout(d)
                | Self::Expires(d) => w.write_vi64(duration_ms(*d, "message_parameter.duration")?),
                Self::AuthorizationToken(token) => {
                    w.try_with_vi64_len(usize::MAX, |w| token.encode(w))?;
                }
                Self::LargestObject(location) => location.encode(w)?,
                Self::Paused(value) | Self::IncludeProperties(value) => {
                    w.write_u8(u8::from(*value))
                }
                Self::SubscriberPriority(priority) => w.write_u8(priority.0),
                Self::LocationFilter(filter) => filter.encode(w)?,
                Self::GroupOrder(order) => w.write_u8(u8::from(*order)),
                Self::FillParameters(inner) => Self::encode_scope(inner, Scope::Fill, w)?,
                Self::SubgroupFilter(filter)
                | Self::ObjectIdFilter(filter)
                | Self::PriorityFilter(filter)
                | Self::ObjectPropertyFilter(filter)
                | Self::TrackPropertyFilter(filter) => RangeFilter::encode(filter.as_ref(), w)?,
                Self::NewGroupRequest(group) => w.write_vi64(*group),
                Self::TrackNamespacePrefix(prefix) => prefix.encode(w)?,
                Self::SubscribeTracksId(id) => w.write_vi64(id.0),
            }
        }
        Ok(())
    }

    pub(crate) fn decode_list<C: ByteCursor>(
        c: &mut C,
        message: u64,
        field: FieldSpec,
    ) -> MoqFormatResult<Vec<Self>> {
        c.scope(field, |c| Self::decode_scope(c, Scope::Message(message)))
    }

    fn decode_scope<C: ByteCursor>(c: &mut C, scope: Scope) -> MoqFormatResult<Vec<Self>> {
        let f = ParameterEntry::F;
        let block_len = c.remaining();
        let count = c.vi64(f.count)?;
        let mut previous = 0u64;
        // Never allocate from an unchecked peer count. Each iteration reads a
        // discriminator and either consumes its value or terminates the parse.
        let mut values = Vec::new();
        for index in 0..count {
            let entry = c.scope_indexed(f.parameter, index as u32, |c| {
                let kind = c.try_map_vi64(f.type_delta, |delta| {
                    let key = previous.checked_add(delta).ok_or(
                        MoqFormatError::DeltaEncodingOverflow {
                            base: previous,
                            delta,
                        },
                    )?;
                    let kind = ParameterType::try_from(key)?;
                    scope.check(kind, delta == 0)?;
                    Ok::<_, MoqFormatError>(kind)
                })?;
                previous = kind.into();
                c.computed(f.parameter_type, || {
                    (SyntaxValue::UInt(previous), kind.inspect_label())
                });
                let value = Self::decode_value(kind, c).map_err(|error| match error {
                    MoqFormatError::Wire(source @ WireCodecError::UnexpectedEof { .. })
                    | MoqFormatError::UnexpectedEof { source, .. } => {
                        MoqFormatError::TruncatedParameter {
                            key: previous,
                            block_offset: block_len - c.remaining(),
                            source,
                        }
                    }
                    other => other,
                })?;
                Ok::<_, MoqFormatError>(ParameterEntry { value })
            })?;
            values.push(entry.value);
        }
        Ok(values)
    }

    fn decode_value<C: ByteCursor>(kind: ParameterType, c: &mut C) -> MoqFormatResult<Self> {
        let f = ParameterEntry::F;
        use ParameterType as P;
        let length = |c: &mut C| {
            c.try_map_vi64(f.length, |n| {
                usize::try_from(n).map_err(|_| MoqFormatError::FieldLengthExceeded {
                    field: "message_parameter.length",
                    length: n,
                    max: usize::MAX as u64,
                })
            })
        };
        Ok(match kind {
            P::ObjectDeliveryTimeout => {
                Self::ObjectDeliveryTimeout(Duration::from_millis(c.vi64(f.value)?))
            }
            P::RendezvousTimeout => {
                Self::RendezvousTimeout(Duration::from_millis(c.vi64(f.value)?))
            }
            P::SubgroupDeliveryTimeout => {
                Self::SubgroupDeliveryTimeout(Duration::from_millis(c.vi64(f.value)?))
            }
            P::FillTimeout => Self::FillTimeout(Duration::from_millis(c.vi64(f.value)?)),
            P::Expires => Self::Expires(Duration::from_millis(c.vi64(f.value)?)),
            P::LargestObject => Self::LargestObject(c.scope(f.value, Location::decode_wire)?),
            P::AuthorizationToken => {
                let len = length(c)?;
                Self::AuthorizationToken(c.sub_bytes(f.value, len, AuthToken::decode_wire)?)
            }
            P::Paused | P::IncludeProperties => {
                let value = c.try_map_u8(f.value, |n| match n {
                    0 => Ok(false),
                    1 => Ok(true),
                    _ => Err(MoqFormatError::InvalidParameter(kind.into())),
                })?;
                if kind == P::Paused {
                    Self::Paused(value)
                } else {
                    Self::IncludeProperties(value)
                }
            }
            P::SubscriberPriority => Self::SubscriberPriority(SubscriberPriority(c.u8(f.value)?)),
            P::LocationFilter => {
                Self::LocationFilter(c.scope(f.value, LocationFilter::decode_wire)?)
            }
            P::GroupOrder => Self::GroupOrder(c.try_map_u8(f.value, GroupOrder::try_from)?),
            P::FillParameters => Self::FillParameters(
                c.scope(f.value, |inner| Self::decode_scope(inner, Scope::Fill))?,
            ),
            P::SubgroupFilter
            | P::ObjectIdFilter
            | P::PriorityFilter
            | P::ObjectPropertyFilter
            | P::TrackPropertyFilter => {
                let len = length(c)?;
                let filter = RangeFilter::decode(c, kind, f.value, len)?;
                match kind {
                    P::SubgroupFilter => Self::SubgroupFilter(filter),
                    P::ObjectIdFilter => Self::ObjectIdFilter(filter),
                    P::PriorityFilter => Self::PriorityFilter(filter),
                    P::ObjectPropertyFilter => Self::ObjectPropertyFilter(filter),
                    P::TrackPropertyFilter => Self::TrackPropertyFilter(filter),
                    _ => unreachable!(),
                }
            }
            P::NewGroupRequest => Self::NewGroupRequest(c.vi64(f.value)?),
            P::TrackNamespacePrefix => {
                Self::TrackNamespacePrefix(c.scope(f.value, TrackNamespace::decode_wire)?)
            }
            P::SubscribeTracksId => Self::SubscribeTracksId(RequestId(c.vi64(f.value)?)),
        })
    }
}
