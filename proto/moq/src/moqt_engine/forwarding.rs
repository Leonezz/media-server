//! Object forwarding is independent of MSF and LOC. Keep the exact property
//! block and payload. Only connection-local aliases, deltas and stream IDs
//! are regenerated on a downstream hop.
use std::{fmt, time::Instant};

use bytes::{Bytes, BytesMut};
use moq_adapter::egress::MoqStandardTrackKind;
use moq_formats::{
    primitives::{
        GroupId, Location, ObjectId, PublisherPriority, RequestId, SubgroupId, SubscriberPriority,
        TrackAlias,
    },
    transport::{
        data_streams::{
            FetchObjectRecord, ObjectDatagram, ObjectStatus, SubgroupHeader, SubgroupIdMode,
            SubgroupObjectRecord, validate_opaque_properties,
        },
        error_codes::StreamResetErrorCode,
        params::GroupOrder,
    },
};
use moq_quinn_proto::StreamId;
use wire_codec::{ByteWriter, WireEncode};

use super::{MoqtSessionEngine, MoqtTransportAction, OutboundSubgroupKey};
use crate::errors::{MoqProtoError, MoqProtoResult};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ObjectMode {
    #[default]
    Media,
    Opaque,
}

/// A forwarded datagram may not fit on the next hop even without a delivery
/// deadline. Local publishers still need to learn about QUIC rejections.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DatagramSource {
    Media,
    Forwarded { expires_at: Option<Instant> },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubgroupSource {
    Media(MoqStandardTrackKind),
    Forwarded {
        priority: PublisherPriority,
        end_of_group_on_fin: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObjectDelivery {
    Datagram {
        end_of_group: bool,
    },
    Subgroup {
        id: SubgroupId,
        /// This object starts the original subgroup. A filtered stream can
        /// start later than the original and must leave this flag clear.
        first_object: bool,
        end_of_group_on_fin: bool,
    },
}

#[derive(Clone, PartialEq, Eq)]
pub struct ForwardedObject {
    pub location: Location,
    pub delivery: ObjectDelivery,
    pub publisher_priority: PublisherPriority,
    pub status: ObjectStatus,
    pub raw_properties: Bytes,
    pub payload: Bytes,
}

impl fmt::Debug for ForwardedObject {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ForwardedObject")
            .field("location", &self.location)
            .field("delivery", &self.delivery)
            .field("publisher_priority", &self.publisher_priority)
            .field("status", &self.status)
            .field("property_bytes", &self.raw_properties.len())
            .field("payload_bytes", &self.payload.len())
            .finish()
    }
}

#[derive(Clone, PartialEq, Eq)]
pub enum ObjectEvent {
    /// A fragmented live record has a location but no complete payload yet.
    /// Only advance LARGEST_OBJECT. A later Live event owns delivery.
    Started {
        location: Location,
    },
    Live {
        object: ForwardedObject,
        /// A source stream is scoped to its session. Datagrams have no stream.
        stream_id: Option<StreamId>,
        /// First byte of this record, used for cache retention.
        received_at: Instant,
        /// Last header byte, the origin of OBJECT_DELIVERY_TIMEOUT (§5.2).
        header_received_at: Instant,
    },
    /// FIN and RESET must not be inferred from the next group to arrive.
    SubgroupEnded {
        stream_id: StreamId,
        /// Upstream FIN or RESET, even when binding the alias took longer.
        received_at: Instant,
        group: GroupId,
        subgroup: SubgroupId,
        last: ObjectId,
        end_of_group_on_fin: bool,
        reset: Option<StreamResetErrorCode>,
    },
    Fetched {
        record: FetchObjectRecord,
        raw_properties: Bytes,
        received_at: Instant,
    },
    MalformedTrack,
}

impl fmt::Debug for ObjectEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Started { location } => f.debug_tuple("Started").field(location).finish(),
            Self::Live { object, .. } => object.fmt(f),
            Self::SubgroupEnded {
                stream_id,
                received_at: _,
                group,
                subgroup,
                last,
                end_of_group_on_fin,
                reset,
            } => f
                .debug_struct("SubgroupEnded")
                .field("stream_id", stream_id)
                .field("group", group)
                .field("subgroup", subgroup)
                .field("last", last)
                .field("end_of_group_on_fin", end_of_group_on_fin)
                .field("reset", reset)
                .finish(),
            Self::Fetched { record, .. } => record.fmt(f),
            Self::MalformedTrack => f.write_str("MalformedTrack"),
        }
    }
}

impl MoqtSessionEngine {
    /// A relay sending a publication can only write to an established alias.
    /// Underlying QUIC stream allocation and FIN accounting are shared with
    /// media delivery. A forwarded subgroup never participates in GOP eviction.
    pub fn forward_object(
        &mut self,
        track_alias: TrackAlias,
        object: &ForwardedObject,
        subscriber: SubscriberPriority,
        order: GroupOrder,
        deadlines: super::ForwardingDeadlines,
    ) -> MoqProtoResult<bool> {
        let expires_at = deadlines.earliest();
        if self.closed {
            return Ok(false);
        }
        let Some(default_priority) = self.active_egress_priority(track_alias) else {
            return Ok(false);
        };
        let location = object.location;
        let mut buf = BytesMut::new();
        let mut writer = ByteWriter::new(&mut buf);
        let ObjectDelivery::Subgroup {
            id,
            first_object,
            end_of_group_on_fin,
        } = object.delivery
        else {
            let ObjectDelivery::Datagram { end_of_group } = object.delivery else {
                unreachable!()
            };
            if expires_at.is_some_and(|end| end <= self.now) {
                return Ok(false);
            }
            ObjectDatagram {
                track_alias,
                group_id: location.group,
                object_id: Some(location.object),
                // The receiving subscription supplies the implicit value (§10.4).
                publisher_priority: (object.publisher_priority != default_priority)
                    .then_some(object.publisher_priority),
                end_of_group,
                properties: vec![],
                status: object.status,
                payload: object.payload.clone(),
            }
            .encode_opaque(&mut writer, &object.raw_properties)?;
            self.pending_actions
                .push(MoqtTransportAction::SendDatagram {
                    source: DatagramSource::Forwarded { expires_at },
                    track_alias,
                    location,
                    bytes: buf.freeze(),
                });
            return Ok(true);
        };
        let key = OutboundSubgroupKey {
            track_alias,
            group_id: location.group,
            subgroup_id: id,
        };
        if self.stopped_subgroups.contains(&key) {
            return Ok(false);
        }
        if expires_at.is_some_and(|end| end <= self.now) {
            self.interrupt_forwarding(key, StreamResetErrorCode::DeliveryTimeout);
            return Ok(false);
        }
        let source = SubgroupSource::Forwarded {
            priority: object.publisher_priority,
            end_of_group_on_fin,
        };
        let previous = self.outbound_subgroups.get(&key);
        let delta = if let Some(stream) = previous {
            if stream.finished {
                return Ok(false);
            }
            if stream.source != source || first_object {
                return Err(MoqProtoError::Protocol("inconsistent subgroup header"));
            }
            location
                .object
                .0
                .checked_sub(stream.previous_object.0)
                .and_then(|n| n.checked_sub(1))
                .ok_or(MoqProtoError::Protocol("non-increasing subgroup Object ID"))?
        } else {
            SubgroupHeader {
                track_alias,
                group_id: location.group,
                subgroup_id_mode: SubgroupIdMode::Explicit(id),
                publisher_priority: Some(object.publisher_priority),
                has_properties: true,
                end_of_group_on_fin,
                first_object,
            }
            .encode(&mut writer)?;
            location.object.0
        };
        let header_len = writer.len();
        validate_opaque_properties(&object.raw_properties, location)?;
        SubgroupObjectRecord {
            object_id_delta: delta,
            properties: vec![],
            status: object.status,
            payload: object.payload.clone(),
        }
        .encode_opaque(&mut writer, true, &object.raw_properties)?;
        let bytes = buf.len();
        let queued = if previous.is_some() {
            self.append_subgroup(key, location.object, buf.freeze())?
        } else {
            let priority =
                object_priority(subscriber, object.publisher_priority, order, location.group);
            self.open_subgroup(key, source, priority, location.object, buf.freeze(), false)?
        };
        if queued
            && !self
                .outbound_subgroups
                .get_mut(&key)
                .expect("queued subgroup")
                .deadlines
                .queue(header_len, bytes, deadlines)
        {
            self.interrupt_forwarding(key, StreamResetErrorCode::ExcessiveLoad);
            return Ok(false);
        }
        Ok(queued)
    }

    /// Cancel an accepted inbound PUBLISH or a local upstream request. Retire
    /// its alias and streams even if the peer never sends a terminal message.
    pub fn cancel_upstream(&mut self, id: RequestId, code: StreamResetErrorCode) {
        if let Some(&sid) = self.peer_req_id_to_stream.get(&id) {
            self.finish_peer_request(id);
            self.retire_request(id);
            self.abort_request_stream(sid, code);
        } else {
            self.cancel_local_request(id, code);
        }
    }
}

// Smaller numbers are more urgent on the wire. Quinn gives larger signed
// values precedence. Reserve the top band for control and request responses.
fn object_priority(
    subscriber: SubscriberPriority,
    publisher: PublisherPriority,
    order: GroupOrder,
    group: GroupId,
) -> i32 {
    let rank = i32::from(subscriber.0) << 8 | i32::from(publisher.0);
    let group = group.0.min(0x3fff) as i32;
    let order = match order {
        GroupOrder::Ascending => group,
        GroupOrder::Descending => 0x3fff - group,
    };
    -((rank << 14) | order)
}
