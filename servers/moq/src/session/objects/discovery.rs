//! Only a PUBLISH_NAMESPACE announces a namespace. Only direct PUBLISH
//! sources can produce offers. Discovery never acquires an upstream (§§3.6, 4).
use std::collections::{BTreeMap, BTreeSet};

use super::*;
use crate::session::binding::restrict_expiry;

#[cfg(test)]
mod tests;

// Bound aggregate namespace announcements across one peer's request streams.
const MAX_NAMES: usize = MAX_ROUTES / MAX_REQUESTS;
type Announcements = BTreeMap<TrackNamespace, Option<Deadline>>;

pub(super) struct Watch {
    pub(super) namespace: TrackNamespace,
    pub(super) tracks: bool,
    pub(super) grant: Grant,
    parameters: Vec<Param>,
    advertised: Announcements,
    // Unrelated arrivals cannot renew an expired candidate.
    expired: HashSet<TrackNamespace>,
    // Prefix changes preserve sent and skipped offers (§§3.6.3, 9.5.2).
    seen: HashSet<Uuid>,
}

impl Watch {
    fn new(
        namespace: TrackNamespace,
        tracks: bool,
        grant: Grant,
        mut parameters: Vec<Param>,
    ) -> Self {
        // Only initial subscription parameters are inherited. Credentials
        // and prefix updates never belong on a derived PUBLISH.
        parameters.retain(|p| {
            matches!(
                p,
                Param::ObjectDeliveryTimeout(_)
                    | Param::SubgroupDeliveryTimeout(_)
                    | Param::Paused(_)
                    | Param::SubscriberPriority(_)
                    | Param::LocationFilter(_)
                    | Param::GroupOrder(_)
                    | Param::FillParameters(_)
                    | Param::IncludeProperties(_)
            )
        });
        Self {
            namespace,
            tracks,
            grant,
            parameters,
            advertised: BTreeMap::new(),
            expired: HashSet::new(),
            seen: HashSet::new(),
        }
    }

    pub(super) fn deadline(&self) -> Option<Deadline> {
        self.grant
            .expires_at
            .into_iter()
            .chain(self.advertised.values().copied().flatten())
            .min()
    }

    fn update(&mut self, mut grant: Grant, parameters: Vec<Param>) {
        restrict_expiry(&mut grant, &self.grant);
        self.grant = grant;
        for parameter in parameters {
            match parameter {
                Param::TrackNamespacePrefix(prefix) => {
                    self.namespace = prefix;
                    // OK implicitly withdraws names outside the new prefix.
                    self.advertised
                        .retain(|name, _| name.starts_with_prefix(&self.namespace));
                }
                Param::Paused(_) if self.tracks => {
                    self.parameters.retain(|p| !matches!(p, Param::Paused(_)));
                    self.parameters.push(parameter);
                }
                _ => {}
            }
        }
    }

    fn authorize(&self, router: &Router, key: Key, candidate: Candidate<'_>) -> Option<Grant> {
        let peer = router.peers.get(&key.peer)?;
        authorize_candidate(
            &router.auth,
            peer.addr,
            &peer.session_id,
            &self.namespace,
            &self.grant,
            candidate,
        )
        .ok()
        .filter(|grant| !grant.is_expired())
    }

    fn announcements(&mut self, router: &Router, key: Key) -> Option<Announcements> {
        let active: BTreeSet<_> = router
            .namespaces
            .iter()
            .filter(|(owner, publication)| {
                owner.peer != key.peer && !publication.grant.is_expired()
            })
            .map(|(_, publication)| &publication.namespace)
            .collect();
        self.expired.retain(|name| active.contains(name));
        let mut next = BTreeMap::new();
        for name in active {
            if !name.starts_with_prefix(&self.namespace) || self.expired.contains(name) {
                continue;
            }
            let prior = self.advertised.get(name).copied().flatten();
            if prior.is_some_and(|until| until <= Deadline::now()) {
                self.expired.insert(name.clone());
                continue;
            }
            let Some(grant) = self.authorize(router, key, Candidate::Namespace(name)) else {
                continue;
            };
            if next.len() >= MAX_NAMES {
                return None;
            }
            next.insert(
                name.clone(),
                prior.into_iter().chain(grant.expires_at).min(),
            );
        }
        // Suppressions live until the corresponding remote publication
        // disappears, even across prefix changes. They share the same cap.
        (next.len() + self.expired.len() <= MAX_NAMES).then_some(next)
    }

    fn publish_changes(&mut self, router: &Router, key: Key, next: Announcements) {
        for old in self
            .advertised
            .keys()
            .filter(|name| !next.contains_key(*name))
        {
            router.send(key.peer, Action::Announce(key.id, old.clone(), false));
        }
        for (name, &deadline) in next
            .iter()
            .filter(|(name, _)| !self.advertised.contains_key(*name))
        {
            router.send_until(
                key.peer,
                Action::Announce(key.id, name.clone(), true),
                deadline,
            );
        }
        self.advertised = next;
    }
}

impl Router {
    pub(super) fn discovery(&mut self, key: Key, event: DiscoveryEvent, grant: Grant) {
        let owner = Key {
            peer: key.peer,
            id: event.request_id(),
        };
        let update = matches!(event, DiscoveryEvent::DiscoveryUpdated { .. }).then_some(key.id);
        if update.is_none()
            && (self.watches.len() >= MAX_ROUTES
                || self.watches.keys().filter(|k| k.peer == key.peer).count() >= MAX_REQUESTS)
        {
            return self.reject(key, None, Code::ExcessiveLoad, "discovery limit reached");
        }
        let mut watch = match event {
            DiscoveryEvent::SubscribeNamespaceRequested { request, .. } => {
                Watch::new(request.namespace_prefix, false, grant, Vec::new())
            }
            DiscoveryEvent::SubscribeTracksRequested { request, .. } => {
                Watch::new(request.namespace_prefix, true, grant, request.parameters)
            }
            DiscoveryEvent::DiscoveryUpdated { update, .. } => {
                let Some(mut prior) = self.watches.remove(&owner) else {
                    return;
                };
                prior.update(grant, update.parameters);
                prior
            }
            _ => return,
        };
        let names = if watch.tracks {
            None
        } else if let Some(names) = watch.announcements(self, owner) {
            Some(names)
        } else {
            self.reject(
                key,
                update.map(|_| owner),
                Code::NamespaceTooLarge,
                "namespace limit reached",
            );
            return self.remove_watch(owner);
        };
        // The response must precede announcements and offers in the peer FIFO.
        if !self.send_until(
            key.peer,
            Action::Discovery(owner.id, update),
            watch.grant.expires_at,
        ) {
            return self.remove_watch(owner);
        }
        if let Some(names) = names {
            watch.publish_changes(self, owner, names);
        } else {
            self.offer_tracks(owner, &mut watch);
        }
        self.watches.insert(owner, watch);
    }

    pub(super) fn refresh_discovery(&mut self) {
        let keys: Vec<_> = self.watches.keys().copied().collect();
        for key in keys {
            let Some(mut watch) = self.watches.remove(&key) else {
                continue;
            };
            if watch.grant.is_expired() {
                self.send(key.peer, Action::EndDiscovery(key.id));
                self.remove_watch(key);
                continue;
            }
            if watch.tracks {
                self.offer_tracks(key, &mut watch);
            } else if let Some(names) = watch.announcements(self, key) {
                watch.publish_changes(self, key, names);
            } else {
                self.send(key.peer, Action::EndDiscovery(key.id));
                self.remove_watch(key);
                continue;
            }
            self.watches.insert(key, watch);
        }
    }

    // An outbound PUBLISH owns a reader slot before it receives a request
    // ID. A direct SUBSCRIBE racing its Started callback must see that slot.
    pub(super) fn reader_capacity(&self, peer: PeerId) -> bool {
        let mut total = self.readers.len();
        let mut local = self.readers.keys().filter(|k| k.peer == peer).count();
        for open in self.opening.values() {
            if matches!(
                open.purpose,
                Purpose::Offer { .. } | Purpose::Withdrawn { .. }
            ) {
                total += 1;
                local += usize::from(open.peer == peer);
            }
        }
        total < MAX_ROUTES && local < MAX_REQUESTS
    }

    fn offer_tracks(&mut self, key: Key, watch: &mut Watch) {
        let mut own = HashSet::new();
        let mut active = BTreeMap::new();
        for (origin, source) in &self.sources {
            if source.owner.is_some() || !source.established() {
                continue;
            }
            if origin.peer == key.peer {
                own.insert(source.track.clone());
            } else if let Some(track) = self.tracks.get(&source.track) {
                active.insert(source.track.clone(), track.generation);
            }
        }
        let generations: HashSet<_> = active.values().copied().collect();
        watch
            .seen
            .retain(|generation| generations.contains(generation));
        active.retain(|track, _| {
            track.namespace.starts_with_prefix(&watch.namespace) && !own.contains(track)
        });
        self.withdraw_offers(key, |track| active.contains_key(track));
        let settings = SubscriptionSettings::from_parameters(&watch.parameters);
        let fill = watch.parameters.iter().find_map(|p| match p {
            Param::FillParameters(inner) => Some(inner.as_slice()),
            _ => None,
        });
        for (track, generation) in active {
            if watch.seen.contains(&generation) {
                continue;
            }
            // The direct PUBLISH satisfies an already waiting SUBSCRIBE.
            // Replaying discovery after SUBSCRIBE_OK must not create a
            // competing second route for this same arrival.
            if self.readers.iter().any(|(id, reader)| {
                id.peer == key.peer && reader.waiting() && reader.track == track
            }) {
                watch.seen.insert(generation);
                continue;
            }
            let Some(grant) = watch.authorize(
                self,
                key,
                Candidate::Track {
                    track: &track,
                    settings,
                    fill,
                },
            ) else {
                continue;
            };
            let Some((largest, mut properties)) = self.snapshot(key.peer, &track) else {
                self.resume_for_discovery(key.peer, &track);
                continue;
            };
            watch.seen.insert(generation);
            let expiry = grant.expires_at;
            if !self.reader_capacity(key.peer) {
                self.send_until(key.peer, Action::Skipped(key.id, track), expiry);
                continue;
            }
            let mut parameters = watch.parameters.clone();
            // A suppressed property list must not silently change the
            // publisher's preferred order on the child or its initial fill.
            if !parameters.iter().any(|p| matches!(p, Param::GroupOrder(_)))
                && let Ok(summary) = TrackPropertySummary::parse(&properties)
                && summary.default_group_order != GroupOrder::default()
            {
                parameters.push(Param::GroupOrder(summary.default_group_order));
            }
            if parameters
                .iter()
                .any(|p| matches!(p, Param::IncludeProperties(false)))
            {
                properties.clear();
            }
            parameters.retain(|p| !matches!(p, Param::IncludeProperties(_)));
            parameters.push(Param::SubscribeTracksId(key.id));
            if let Some(at) = largest {
                parameters.push(Param::LargestObject(at));
            }
            let reader = Reader::offer(key, track.clone(), grant, &parameters);
            if !self.start(
                key.peer,
                Purpose::Offer {
                    watch: key,
                    reader: Box::new(reader),
                },
                Start::Offer(track.clone(), parameters, properties),
            ) {
                self.send_until(key.peer, Action::Skipped(key.id, track), expiry);
            }
        }
    }

    pub(super) fn remove_watch(&mut self, key: Key) {
        self.watches.remove(&key);
        self.withdraw_offers(key, |_| false);
    }

    fn withdraw_offers(&mut self, key: Key, keep: impl Fn(&FullTrackName) -> bool) {
        // A delayed Started for an erased ticket is cancelled by the router.
        self.opening.retain(|_, open| match &open.purpose {
            Purpose::Offer { watch, reader } if *watch == key => keep(&reader.track),
            Purpose::Withdrawn { watch, track, .. } if *watch == key => keep(track),
            _ => true,
        });
        let mut cancelled = Vec::new();
        for (&id, reader) in &mut self.readers {
            if reader.watch != Some(key) {
                continue;
            }
            if reader.established() {
                // §§3.6, 9.5.2: an accepted PUBLISH owns its own subscription.
                reader.watch = None;
            } else if !keep(&reader.track) {
                cancelled.push(id);
            }
        }
        for id in cancelled {
            self.remove_reader(id, Done::InternalError);
        }
    }
}
