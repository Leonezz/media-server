//! A standalone FETCH has its own bidi response. A fill belongs to an
//! existing subscription or update and can only fail on its data stream.
use moq_adapter::egress::FetchWindow;
use moq_formats::{
    primitives::{FullTrackName, Location, ObjectId, RequestId},
    transport::{
        data_streams::{FetchHeader, FetchObjectRecord, FetchRangeKind, FetchStreamState},
        error_codes::{RequestErrorCode, SessionErrorCode},
        kvp::RawKeyValuePair,
        messages::{MSG_FETCH, RequestOkMessage, RequestStreamMessage},
        params::{GroupOrder, MessageParameter},
    },
};
use tokio_util::bytes::{Bytes, BytesMut};
use wire_codec::{ByteWriter, WireEncode};

use super::{
    InboundFetch, MAX_PENDING_STREAMS, MAX_QUEUED_STREAM_BYTES, MoqtSessionEngine,
    MoqtTransportAction, OutboundUniContext,
};
use crate::errors::{MoqProtoError, MoqProtoResult};

const FETCH_PRIORITY: i32 = 500_000;

#[derive(Debug)]
pub(super) struct OutboundFetch {
    pub(super) subscription: Option<RequestId>,
    stage: Stage,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    AwaitingFill,
    Sending,
    ResetAfterHeader,
}

/// Prepare bytes before committing the response. A valid empty range still
/// sends its header and FIN. Descending order reverses groups, never objects.
fn encode_fetch(
    request_id: RequestId,
    order: GroupOrder,
    window: &FetchWindow,
) -> MoqProtoResult<Bytes> {
    let mut data = BytesMut::new();
    let mut writer = ByteWriter::new(&mut data);
    FetchHeader { request_id }.encode(&mut writer)?;
    let mut state = FetchStreamState::new(order);
    let mut append = |record: FetchObjectRecord| -> MoqProtoResult<()> {
        if let FetchObjectRecord::Object { payload, .. } = &record
            && payload.len() > MAX_QUEUED_STREAM_BYTES.saturating_sub(writer.len())
        {
            return Err(MoqProtoError::RequestUnavailable);
        }
        state.encode(&record, &mut writer)?;
        if writer.len() > MAX_QUEUED_STREAM_BYTES {
            return Err(MoqProtoError::RequestUnavailable);
        }
        Ok(())
    };
    let gone = |end| FetchObjectRecord::EndOfRange {
        kind: FetchRangeKind::Gone,
        end,
    };
    if order == GroupOrder::Ascending
        && let Some((_, end)) = window.gone()
    {
        append(gone(end))?;
    }
    let mut groups = window.objects().chunk_by(|a, b| a.group_id == b.group_id);
    let ordered = std::iter::from_fn(|| match order {
        GroupOrder::Ascending => groups.next(),
        GroupOrder::Descending => groups.next_back(),
    });
    for group in ordered {
        let last = group.last().expect("chunk_by yields nonempty groups");
        // Even when groups descend, the evicted prefix of a partially
        // retained group precedes its first available object (§3.2.2).
        if order == GroupOrder::Descending
            && let Some((_, end)) = window.gone()
            && end.group == last.group_id
        {
            append(gone(end))?;
        }
        for object in group {
            append(FetchObjectRecord::Object {
                group_id: object.group_id,
                subgroup_id: window.subgroup_id(),
                object_id: object.object_id,
                publisher_priority: object.publisher_priority,
                properties: object.properties.clone(),
                payload: object.payload.clone(),
            })?;
        }
        if Some(last.location()) == window.track_end() {
            append(FetchObjectRecord::EndOfTrack)?;
        } else if window.ends_group(last.group_id) {
            append(FetchObjectRecord::EndOfGroup)?;
        }
    }
    if order == GroupOrder::Descending
        && let Some((start, end)) = window.gone()
    {
        let retained_tail = window
            .objects()
            .first()
            .is_some_and(|o| o.group_id == end.group);
        if !retained_tail {
            append(gone(end))?;
        }
        if start.group < end.group {
            // Split the known non-existent suffix from earlier evictions.
            if let Some(limit) = window.absent_tail() {
                append(FetchObjectRecord::EndOfRange {
                    kind: FetchRangeKind::NonExistent,
                    end: limit,
                })?;
            }
            append(gone(Location {
                group: start.group,
                object: ObjectId(u64::MAX),
            }))?;
        }
    }
    Ok(data.freeze())
}

impl MoqtSessionEngine {
    pub(super) fn register_fetch(
        &mut self,
        id: RequestId,
        track: FullTrackName,
        subscription: Option<RequestId>,
        order: GroupOrder,
    ) -> MoqProtoResult<()> {
        if self.inbound_fetches.len() >= MAX_PENDING_STREAMS
            || self.inbound_fetches.contains_key(&id)
        {
            return Err(MoqProtoError::RequestUnavailable);
        }
        self.inbound_fetches.insert(
            id,
            InboundFetch {
                track,
                subscription,
                state: FetchStreamState::new(order),
                stream_id: None,
            },
        );
        Ok(())
    }

    pub(super) fn expect_outbound_fill(&mut self, subscription: RequestId, id: RequestId) {
        if self.outbound_fetches.len() >= MAX_PENDING_STREAMS {
            return self.fail_session(
                SessionErrorCode::InternalError,
                "pending fill capacity exhausted",
            );
        }
        self.outbound_fetches.insert(
            id,
            OutboundFetch {
                subscription: Some(subscription),
                stage: Stage::AwaitingFill,
            },
        );
    }

    pub fn fulfill_fetch(
        &mut self,
        id: RequestId,
        order: GroupOrder,
        largest: Option<Location>,
        track_properties: Vec<RawKeyValuePair>,
        window: &FetchWindow,
    ) -> bool {
        let Some(sid) = self.pending_peer_stream(id, MSG_FETCH) else {
            return false;
        };
        if self.outbound_fetches.len() >= MAX_PENDING_STREAMS {
            self.reject_request(
                id,
                RequestErrorCode::ExcessiveLoad,
                "too many pending fetches",
            );
            return false;
        }
        let bytes = match encode_fetch(id, order, window) {
            Ok(bytes) => bytes,
            Err(error) => {
                let code = match error {
                    MoqProtoError::RequestUnavailable => RequestErrorCode::ExcessiveLoad,
                    _ => RequestErrorCode::InternalError,
                };
                self.reject_request(id, code, "cannot encode requested objects");
                return false;
            }
        };
        let ok = RequestStreamMessage::RequestOk(RequestOkMessage {
            parameters: largest
                .map(MessageParameter::LargestObject)
                .into_iter()
                .collect(),
            track_properties,
        });
        if !self.write_response(sid, ok, true) {
            return false;
        }
        self.finish_peer_request(id);
        self.outbound_fetches.insert(
            id,
            OutboundFetch {
                subscription: None,
                stage: Stage::Sending,
            },
        );
        self.queue_fetch_stream(id, bytes, true);
        true
    }

    pub fn fulfill_fill(&mut self, id: RequestId, order: GroupOrder, window: &FetchWindow) -> bool {
        if !self
            .outbound_fetches
            .get(&id)
            .is_some_and(|f| f.stage == Stage::AwaitingFill)
        {
            return false;
        }
        match encode_fetch(id, order, window) {
            Ok(bytes) => {
                self.outbound_fetches
                    .get_mut(&id)
                    .expect("registered fill")
                    .stage = Stage::Sending;
                self.queue_fetch_stream(id, bytes, true);
                true
            }
            Err(_) => {
                self.abort_fill(id);
                false
            }
        }
    }

    /// §3.4.1. When no media can be supplied, the subscriber still needs
    /// the FETCH_HEADER to attribute the reset to this particular fill.
    pub fn abort_fill(&mut self, id: RequestId) {
        let Some(fetch) = self.outbound_fetches.get_mut(&id) else {
            return;
        };
        if fetch.stage != Stage::AwaitingFill {
            return;
        }
        let Ok(bytes) = (FetchHeader { request_id: id }).encode_to_bytes() else {
            return self.fail_session(SessionErrorCode::InternalError, "cannot encode fill header");
        };
        fetch.stage = Stage::ResetAfterHeader;
        self.queue_fetch_stream(id, bytes, false);
    }

    fn queue_fetch_stream(&mut self, request_id: RequestId, initial_bytes: Bytes, fin: bool) {
        self.pending_actions
            .push(MoqtTransportAction::OpenUniDataStream {
                context: OutboundUniContext::Fetch {
                    request_id,
                    priority: FETCH_PRIORITY,
                },
                initial_bytes,
                fin,
            });
    }

    pub(super) fn cancel_outbound_fetch(&mut self, request_id: RequestId) {
        let Some(fetch) = self.outbound_fetches.remove(&request_id) else {
            return;
        };
        let before = self.pending_actions.len();
        self.pending_actions.retain(|action| {
            !matches!(action,
                MoqtTransportAction::OpenUniDataStream {
                    context: OutboundUniContext::Fetch { request_id: id, .. }, ..
                } if *id == request_id
            )
        });
        if fetch.stage != Stage::AwaitingFill && self.pending_actions.len() == before {
            self.pending_actions
                .push(MoqtTransportAction::CancelFetch { request_id });
        }
    }

    pub(crate) fn notify_fetch_finished(&mut self, id: RequestId) {
        self.outbound_fetches.remove(&id);
    }
}

#[cfg(test)]
mod tests {
    use moq_adapter::egress::{MoqEgressEngine, MoqStandardTrackKind};
    use moq_formats::{primitives::GroupId, transport::data_streams::UniStreamHeader};
    use wire_codec::{ByteReader, WireDecode};

    use super::*;

    #[test]
    fn descending_gone_never_expands_a_finite_last_group() {
        let publisher = MoqEgressEngine::with_initial_group(2, GroupId(9));
        let last = Location {
            group: GroupId(5),
            object: ObjectId(3),
        };
        let window = publisher.fetch_window(MoqStandardTrackKind::Video, Location::ZERO, last);
        let wire = encode_fetch(RequestId(2), GroupOrder::Descending, &window).unwrap();
        let mut reader = ByteReader::new(wire);
        assert_eq!(
            UniStreamHeader::decode(&mut reader).unwrap(),
            UniStreamHeader::Fetch(FetchHeader {
                request_id: RequestId(2)
            })
        );
        let mut body = BytesMut::from(reader.read_remaining_bytes().as_ref());
        let mut state = FetchStreamState::new(GroupOrder::Descending);
        for end in [
            last,
            Location {
                group: GroupId(0),
                object: ObjectId(u64::MAX),
            },
        ] {
            assert_eq!(
                state.try_decode(&mut body).unwrap(),
                Some(FetchObjectRecord::EndOfRange {
                    kind: FetchRangeKind::Gone,
                    end
                })
            );
        }
        assert!(body.is_empty());
    }
}
