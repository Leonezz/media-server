use std::{collections::VecDeque, time::Instant};

use client_utils::{
    sink::SequencedMediaFrame,
    tap::{TapDir, TapEvent, TapSignalingEvent, TapTransportKind, WireTap},
};
use moq_formats::{
    loc::LocProperty,
    primitives::{
        FullTrackName, GroupId, ObjectId, PublisherPriority, RequestId, SubgroupId,
        SubscriberPriority,
    },
    transport::{data_streams::ObjectStatus, messages::FetchMode, params::GroupOrder},
};
use tokio_util::bytes::Bytes;

use super::{
    FetchedMoqObject, MoqClientEngine, MoqClientEngineEvent, MoqFetchBatch, MoqSessionMode,
    encode_loc_header_bytes,
};

/// A standalone FETCH is a batch. Live-session FETCHes stream their frames directly.
/// The data FIN and catalog snapshot can arrive in either order.
pub(super) struct StandaloneFetch {
    id: RequestId,
    needs_catalog: bool,
    pending: VecDeque<FetchedMoqObject>,
    batch: MoqFetchBatch,
    finished: bool,
}

impl StandaloneFetch {
    fn new(id: RequestId, needs_catalog: bool) -> Self {
        Self {
            id,
            needs_catalog,
            pending: VecDeque::new(),
            batch: MoqFetchBatch {
                objects: Vec::new(),
                frames: Vec::new(),
            },
            finished: false,
        }
    }

    pub(super) fn push_frame(&mut self, item: SequencedMediaFrame) {
        self.batch.frames.push(item);
    }
}

impl<T: WireTap> MoqClientEngine<T> {
    pub(super) fn start_fetch(&mut self) -> Result<(), &'static str> {
        let MoqSessionMode::PullFetch {
            track_name,
            start,
            end,
            group_order,
        } = self.mode.clone()
        else {
            return Ok(());
        };
        let needs_catalog = track_name != FullTrackName::CATALOG_TRACK_NAME;
        if needs_catalog {
            self.subscribe_catalog()?;
        }
        let params = self.auth_params();
        let mode = FetchMode::Standalone {
            track: FullTrackName::new(self.namespace.clone(), track_name),
            start,
            end,
        };
        let id = self
            .driver
            .moqt_mut()
            .and_then(|moqt| moqt.send_fetch(mode, SubscriberPriority(128), group_order, params))
            .ok_or("standalone FETCH request credit unavailable")?;
        self.fetch = Some(StandaloneFetch::new(id, needs_catalog));
        Ok(())
    }

    /// Issue an in-session `FETCH` (`Standalone`, `RelativeJoining`, or `AbsoluteJoining`) during an active pull session.
    pub fn send_fetch(
        &mut self,
        now: Instant,
        mode: FetchMode,
        group_order: GroupOrder,
    ) -> Option<RequestId> {
        if let FetchMode::Standalone { track, .. } = &mode
            && track.namespace != self.namespace
        {
            return None;
        }
        let params = self.auth_params();
        let req_id = self.driver.moqt_mut()?.send_fetch(
            mode,
            SubscriberPriority(128),
            group_order,
            params,
        )?;
        self.drive(now);
        Some(req_id)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn on_inbound_fetch_object(
        &mut self,
        now: Instant,
        request_id: RequestId,
        track: Option<FullTrackName>,
        group_id: GroupId,
        subgroup_id: SubgroupId,
        object_id: ObjectId,
        publisher_priority: PublisherPriority,
        status: ObjectStatus,
        properties: Vec<LocProperty>,
        payload: Bytes,
    ) {
        let track_name = track
            .map(|t| t.name)
            .or_else(|| match &self.mode {
                MoqSessionMode::PullFetch { track_name, .. } => Some(track_name.clone()),
                _ => None,
            })
            .unwrap_or_else(|| FullTrackName::VIDEO_TRACK_NAME.to_owned());

        let fetched = FetchedMoqObject {
            track_name,
            group_id,
            subgroup_id,
            object_id,
            publisher_priority,
            status,
            properties,
            payload,
        };

        if let Some(fetch) = &mut self.fetch
            && fetch.id == request_id
        {
            fetch.pending.push_back(fetched);
            self.advance_fetch(now);
        } else {
            self.decode_fetched_object(now, Some(request_id), fetched);
        }
    }

    pub(super) fn finish_fetch(&mut self, now: Instant, request_id: RequestId) {
        if let Some(fetch) = &mut self.fetch
            && fetch.id == request_id
        {
            fetch.finished = true;
            self.advance_fetch(now);
        }
    }

    pub(super) fn advance_fetch(&mut self, now: Instant) {
        let Some(fetch) = &mut self.fetch else { return };
        if fetch.needs_catalog && self.ingest.catalog().is_none() {
            return;
        }
        let finished = fetch.finished;
        while let Some(object) = self.fetch.as_mut().and_then(|f| f.pending.pop_front()) {
            self.decode_fetched_object(now, None, object);
        }
        if finished && let Some(fetch) = self.fetch.take() {
            if let Some(moqt) = self.driver.moqt_mut() {
                self.catalog.cancel(moqt);
            }
            self.pending_events
                .push(MoqClientEngineEvent::FetchCompleted(fetch.batch));
        }
    }

    fn decode_fetched_object(
        &mut self,
        now: Instant,
        live_id: Option<RequestId>,
        fetched: FetchedMoqObject,
    ) {
        let unit_id = if T::ENABLED {
            if live_id.is_none()
                && fetched.track_name == FullTrackName::CATALOG_TRACK_NAME
                && !fetched.payload.is_empty()
            {
                self.tap.on_event(
                    now,
                    TapEvent::Signaling(TapSignalingEvent::MsfCatalog {
                        namespace: self.namespace.to_string(),
                        raw_json: fetched.payload.clone(),
                    }),
                );
            }
            let id = self.tap_seq.next_unit_id();
            self.tap.on_event(
                now,
                TapEvent::TransportUnit {
                    id,
                    direction: TapDir::Rx,
                    kind: TapTransportKind::MoqObject {
                        track_alias: live_id.map_or(0, |id| id.0),
                        group_id: fetched.group_id.0,
                        subgroup_id: Some(fetched.subgroup_id.0),
                        object_id: fetched.object_id.0,
                        status: fetched.status.to_wire() as u8,
                        loc_header: encode_loc_header_bytes(&fetched.properties),
                    },
                    payload: fetched.payload.clone(),
                },
            );
            Some(id)
        } else {
            None
        };
        if let Ok(frames) = self.ingest.on_media_object(
            &fetched.track_name,
            fetched.group_id,
            fetched.object_id,
            &fetched.properties,
            fetched.payload.clone(),
        ) {
            for frame in frames {
                let seq = self.emit_sequenced_frame_item(now, frame.frame, unit_id);
                if live_id.is_some() {
                    self.pending_events.push(MoqClientEngineEvent::Frame(seq));
                } else if let Some(fetch) = &mut self.fetch {
                    fetch.push_frame(seq);
                }
            }
        }
        if live_id.is_none()
            && let Some(fetch) = &mut self.fetch
        {
            fetch.batch.objects.push(fetched);
        }
    }
}
