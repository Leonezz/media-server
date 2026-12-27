//! A missing catalog delta freezes selection until an independently
//! authorized Fill and its live suffix have both been reconciled.
use std::time::Instant;

use moq_adapter::{egress::SubscriptionRange, ingest::MoqIngestItem};
use moq_formats::{
    primitives::{FullTrackName, Location, RequestId, TrackAlias},
    transport::params::MessageParameter,
};
use moq_proto::moqt_engine::MoqtSessionEngine;

use super::{CURRENT_GROUP, Fill, Ingest, Object, Phase, fill_deadline};

/// A catalog prefix that is known to be incomplete cannot authorize a
/// transient track set or supply a decoder configuration for later samples.
/// Keep validated media separate from unconfirmed Fill data. Both queues
/// share the same connection budget and the catalog's absolute deadline.
#[derive(Default)]
pub(in crate::session::ingest) struct CatalogWait {
    items: Vec<MoqIngestItem>,
    pub(super) media: Vec<(RequestId, Object)>,
    pub(super) ended: Vec<RequestId>,
}

impl CatalogWait {
    pub(super) fn retained(&self) -> impl Iterator<Item = usize> + '_ {
        self.media
            .iter()
            .map(|(_, obj)| obj.retained())
            .chain(self.items.iter().map(|item| item.frame.retained_bytes()))
    }

    pub(in crate::session::ingest) fn discard(&mut self, id: RequestId, name: &FullTrackName) {
        self.media.retain(|(request, ..)| *request != id);
        self.ended.retain(|request| *request != id);
        self.items
            .retain(|item| item.track_name.as_ref() != Some(name));
    }
}

impl Ingest {
    pub(in crate::session::ingest) fn begin_catalog_fill(&mut self, end: Location) {
        self.depackager.note_catalog_gap(end);
        self.catalog_wait.get_or_insert_default();
    }

    pub(in crate::session::ingest) fn hold_items(
        &mut self,
        moqt: &mut MoqtSessionEngine,
        items: Vec<MoqIngestItem>,
    ) {
        // Aggregate metadata describes a complete snapshot. Only the latest
        // revision is meaningful, and earlier ones may describe removed tracks.
        if items.iter().any(|item| item.track_name.is_none())
            && let Some(wait) = &mut self.catalog_wait
        {
            wait.items.retain(|item| item.track_name.is_some());
        }
        let bytes = items.iter().fold(0usize, |sum, item| {
            sum.saturating_add(item.frame.retained_bytes())
        });
        if self.can_hold(items.len(), bytes) {
            self.catalog_wait
                .as_mut()
                .expect("catalog in progress")
                .items
                .extend(items);
        } else {
            moqt.close_session("MSF catalog wait buffer full");
        }
    }

    pub(super) fn release_catalog(
        &mut self,
        moqt: &mut MoqtSessionEngine,
        now: Instant,
        alias: TrackAlias,
    ) {
        // Reconcile once, after draining both Fill and the queued live suffix,
        // so an intermediate catalog cannot start a transient subscription.
        self.reconcile_catalog(moqt, self.depackager.declared_media_track_names());
        let Some(mut wait) = self.catalog_wait.take() else {
            return;
        };
        wait.items.retain(|item| {
            item.track_name
                .as_ref()
                .is_none_or(|name| self.depackager.is_declared(name))
        });
        self.publish_items(moqt, alias, wait.items);
        for (id, object) in wait.media {
            self.deliver(moqt, now, id, object);
        }
        for id in wait.ended {
            self.cancel_track(id);
        }
    }

    pub(super) fn repair_catalog(
        &mut self,
        moqt: &mut MoqtSessionEngine,
        now: Instant,
        parent: RequestId,
    ) {
        if moqt.is_closed() || self.depackager.catalog_gap().is_none() {
            return;
        }
        let Some(track) = self.tracks.get_mut(&parent) else {
            return;
        };
        let Phase::Accepted { fill, .. } = &mut track.phase else {
            return;
        };
        if track.name.name != FullTrackName::CATALOG_TRACK_NAME || fill.is_some() {
            return;
        }
        // A nested filter requests the current group without moving the live
        // boundary, changing the selected tracks or granting a new subscription.
        let params = vec![MessageParameter::FillParameters(vec![
            MessageParameter::LocationFilter(CURRENT_GROUP),
        ])];
        let Ok(Some(id)) = moqt.send_request_update(parent, params) else {
            self.fail_repair(moqt, parent, "MSF catalog repair unavailable");
            return;
        };
        self.catalog_wait.get_or_insert_default();
        *fill = Some(Fill::AwaitingUpdate {
            id,
            finished: false,
        });
        // The same budget covers the response and all data, even if the
        // FETCH stream arrives or terminates before REQUEST_OK.
        track.deadline = Some(fill_deadline(now));
    }

    pub(super) fn confirm_update(
        &mut self,
        moqt: &mut MoqtSessionEngine,
        now: Instant,
        parent: RequestId,
        update: RequestId,
        largest: Option<Location>,
    ) {
        let Some(track) = self.tracks.get_mut(&parent) else {
            return;
        };
        if track.name.name != FullTrackName::CATALOG_TRACK_NAME {
            track.largest = track.largest.max(largest);
            return;
        }
        let Phase::Accepted { fill, .. } = &mut track.phase else {
            return;
        };
        let Some(Fill::AwaitingUpdate { id, finished }) = *fill else {
            return;
        };
        if id != update {
            return;
        }
        track.largest = track.largest.max(largest);
        *fill = SubscriptionRange::fill(CURRENT_GROUP, largest)
            .map(|range| Fill::Receiving { id, range });
        if fill.is_none() {
            // No range was authorized. Discard early FETCH objects, but a
            // queued live snapshot might already cover the original gap.
            track.deadline = None;
            self.drain_fill(moqt, now, parent, true);
            return;
        }
        if let Some(end) = track.catalog_fill_end() {
            self.begin_catalog_fill(end);
        }
        self.release(moqt, now, parent);
        if finished {
            self.finish_fill(moqt, now, parent);
        }
    }

    pub(in crate::session::ingest) fn cancel_repair(
        &mut self,
        moqt: &mut MoqtSessionEngine,
        id: RequestId,
    ) -> bool {
        if self.catalog_wait.is_some()
            && self
                .tracks
                .get(&id)
                .is_some_and(|t| t.name.name == FullTrackName::CATALOG_TRACK_NAME)
        {
            self.fail_repair(moqt, id, "MSF catalog ended with an unresolved gap");
            return true;
        }
        if let Some(parent) = self.fill_owner(id)
            && parent != id
        {
            self.fail_repair(moqt, parent, "MSF catalog repair rejected or cancelled");
            return true;
        }
        false
    }

    pub(super) fn fail_repair(
        &mut self,
        moqt: &mut MoqtSessionEngine,
        parent: RequestId,
        reason: &'static str,
    ) {
        self.catalog_wait = None;
        self.cancel_track(parent);
        moqt.close_session(reason);
    }
}
