//! Direct PUBLISH and subscriptions derived from PUBLISH_NAMESPACE share a
//! source table. Request IDs never leave the peer that allocated them.
use super::*;

impl Router {
    pub(in crate::session::objects) fn namespace(
        &mut self,
        key: Key,
        name: TrackNamespace,
        grant: Grant,
    ) {
        if self.namespaces.len() >= MAX_ROUTES
            || self
                .namespaces
                .keys()
                .filter(|k| k.peer == key.peer)
                .count()
                >= MAX_REQUESTS
        {
            return self.reject(key, None, Code::ExcessiveLoad, "namespace limit reached");
        }
        if !self.send_until(key.peer, Action::Namespace(key.id), grant.expires_at) {
            return;
        }
        let interested: HashSet<_> = self
            .readers
            .iter()
            .filter(|(k, r)| k.peer != key.peer && r.track.namespace.starts_with_prefix(&name))
            .map(|(_, r)| r.track.clone())
            .collect();
        self.namespaces.insert(
            key,
            Publication {
                namespace: name,
                grant,
            },
        );
        for track in interested {
            self.connect(&track);
        }
        self.refresh_discovery();
    }

    pub(in crate::session::objects) fn publisher_grant(
        &self,
        owner: Key,
        track: &FullTrackName,
    ) -> Option<Grant> {
        if let Some(source) = self.sources.get(&owner) {
            return (source.established() && source.track == *track && !source.grant.is_expired())
                .then(|| source.grant.clone());
        }
        let publication = self.namespaces.get(&owner)?;
        let peer = self.peers.get(&owner.peer)?;
        admission::authorize_publisher(
            &self.auth,
            peer.addr,
            &peer.session_id,
            &publication.namespace,
            &publication.grant,
            track,
        )
        .ok()
        .filter(|g| !g.is_expired())
    }

    fn can_source(&self, peer: PeerId, track: &FullTrackName) -> bool {
        self.sources.len() < MAX_ROUTES
            && (self.tracks.contains_key(track) || self.tracks.len() < MAX_TRACKS)
            && self.sources.keys().filter(|k| k.peer == peer).count() < MAX_REQUESTS
    }

    pub(in crate::session::objects) fn publish(
        &mut self,
        key: Key,
        request: PublishRequest,
        grant: Grant,
    ) {
        if !self.can_source(key.peer, &request.track) {
            return self.reject(key, None, Code::ExcessiveLoad, "publisher limit reached");
        }
        // §9.19.16. EXPIRES is advisory, including zero (unknown lifetime).
        // The local grant and the publisher's terminal event remain authoritative.
        let settings = SubscriptionSettings::from_parameters(&request.parameters);
        let state =
            match Snapshot::new(request.largest_object(), request.track_properties, settings) {
                Ok(state) => state,
                Err(code) => return self.reject(key, None, code, "invalid track properties"),
            };
        if !self.send_until(
            key.peer,
            Action::Publish(key.id, request.track.clone(), request.track_alias),
            grant.expires_at,
        ) {
            return;
        }
        self.tracks.entry(request.track.clone()).or_default();
        self.sources.insert(
            key,
            Source {
                track: request.track,
                owner: None,
                grant,
                phase: SourcePhase::Confirming(state, Deadline::now() + TIMEOUT),
            },
        );
    }

    pub(in crate::session::objects) fn confirmed(&mut self, key: Key) {
        let Some(source) = self.sources.get_mut(&key) else {
            return;
        };
        let SourcePhase::Confirming(state, _) = &mut source.phase else {
            return;
        };
        let track = source.track.clone();
        source.phase = SourcePhase::Established(Snapshot {
            largest: state.largest,
            properties: std::mem::take(&mut state.properties),
            summary: std::mem::take(&mut state.summary),
            settings: state.settings,
            groups: std::mem::take(&mut state.groups),
            updating: None,
        });
        self.connect(&track);
        self.refresh_discovery();
        self.accept_waiting(&track);
    }

    /// §§7.5, 7.7. A candidate authorized by SUBSCRIBE_TRACKS may be the
    /// only demand for a paused PUBLISH. Obtain a current Largest Object
    /// before offering it, even without an ordinary downstream reader.
    pub(in crate::session::objects) fn resume_for_discovery(
        &mut self,
        subscriber: PeerId,
        track: &FullTrackName,
    ) {
        for (&key, source) in &mut self.sources {
            if SourceScope::External(subscriber).includes(key)
                && source.owner.is_none()
                && source.track == *track
                && !source.grant.is_expired()
                && let SourcePhase::Established(state) = &mut source.phase
                && !state.unrestricted()
                && let Some(change) = state.next_update()
                && let Some(peer) = self.peers.get(&key.peer)
            {
                peer.send_until(
                    Action::UpstreamUpdate(key.id, change),
                    source.grant.expires_at,
                );
            }
        }
    }

    pub(super) fn connect(&mut self, track: &FullTrackName) {
        self.connect_with_request(track, None);
    }

    pub(super) fn connect_with_request(
        &mut self,
        track: &FullTrackName,
        update: Option<(Key, u64)>,
    ) {
        let mut peers = HashSet::new();
        let readers = &self.readers;
        let demand = || {
            readers.iter().filter_map(|(&key, reader)| {
                if reader.track != *track || reader.grant.is_expired() {
                    return None;
                }
                let group = match reader.phase {
                    ReaderPhase::Waiting { new_group, .. } => new_group,
                    ReaderPhase::Offered { .. } => return None,
                    ReaderPhase::Active(_) => {
                        update.filter(|(parent, _)| *parent == key).map(|(_, n)| n)
                    }
                };
                Some((key, reader.settings.priority, group))
            })
        };
        let mut updates = Vec::new();
        for (key, source) in self.sources.iter_mut().filter(|(_, s)| s.track == *track) {
            peers.insert(key.peer);
            if source.grant.is_expired() {
                continue;
            }
            let Some(requested) = demand()
                .filter(|(k, ..)| SourceScope::Subscriber(*k).includes(*key))
                .map(|(_, _, group)| group)
                .max()
            else {
                continue;
            };
            match &mut source.phase {
                SourcePhase::Subscribing(_, groups) => groups.queue(requested),
                SourcePhase::Confirming(state, _) => state.groups.queue(requested),
                SourcePhase::Established(state) => {
                    state.groups.queue(requested);
                    if let Some(change) = state.next_update() {
                        updates.push((*key, change, source.grant.expires_at));
                    }
                }
            }
        }
        for (key, change, expiry) in updates {
            self.send_until(key.peer, Action::UpstreamUpdate(key.id, change), expiry);
        }
        for opening in self.opening.values_mut() {
            if let Purpose::Subscribe {
                track: name,
                groups,
                ..
            } = &mut opening.purpose
                && name == track
            {
                peers.insert(opening.peer);
                groups.queue(
                    demand()
                        .filter(|(k, ..)| k.peer != opening.peer)
                        .filter_map(|(_, _, group)| group)
                        .max(),
                );
            }
        }
        let publishers: Vec<_> = self
            .namespaces
            .iter()
            .filter_map(|(&owner, publication)| {
                if !track.namespace.starts_with_prefix(&publication.namespace)
                    || peers.contains(&owner.peer)
                {
                    return None;
                }
                let grant = self.publisher_grant(owner, track)?;
                let (priority, new_group) = demand()
                    .filter(|(key, ..)| key.peer != owner.peer)
                    .map(|(_, priority, group)| (priority, group))
                    .reduce(|(priority, group), (p, g)| (priority.min(p), group.max(g)))?;
                peers.insert(owner.peer);
                Some((owner, priority, grant, new_group))
            })
            .collect();
        for (owner, priority, grant, new_group) in publishers {
            if self.can_source(owner.peer, track) {
                self.start(
                    owner.peer,
                    Purpose::Subscribe {
                        owner,
                        grant,
                        track: track.clone(),
                        groups: GroupRequests {
                            outstanding: new_group,
                            queued: None,
                        },
                    },
                    Start::Subscribe(track.clone(), priority, new_group),
                );
            }
        }
    }

    pub(in crate::session::objects) fn subscription_started(
        &mut self,
        owner: Key,
        track: FullTrackName,
        initial: Grant,
        groups: GroupRequests,
        key: Option<Key>,
    ) {
        let Some(key) = key else {
            return self.reject_waiting(&track, Code::Unavailable);
        };
        let Some(mut grant) = self.publisher_grant(owner, &track) else {
            self.send(key.peer, Action::Cancel(key.id, Reset::Cancelled));
            return self.reject_waiting(&track, Code::Unavailable);
        };
        // Waiting for QUIC credit cannot extend an earlier grant.
        crate::session::binding::restrict_expiry(&mut grant, &initial);
        if !self.can_source(key.peer, &track)
            || !self
                .readers
                .iter()
                .any(|(k, r)| k.peer != key.peer && r.track == track)
            || self
                .sources
                .iter()
                .any(|(k, s)| k.peer == key.peer && s.track == track)
            || grant.is_expired()
        {
            self.send(key.peer, Action::Cancel(key.id, Reset::Cancelled));
            return self.reject_waiting(&track, Code::Unavailable);
        }
        self.tracks.entry(track.clone()).or_default();
        self.sources.insert(
            key,
            Source {
                track,
                owner: Some(owner),
                grant,
                phase: SourcePhase::Subscribing(Deadline::now() + TIMEOUT, groups),
            },
        );
    }

    pub(in crate::session::objects) fn connected(
        &mut self,
        key: Key,
        track: FullTrackName,
        largest: Option<Location>,
        properties: Properties,
    ) {
        let Some(source) = self.sources.get_mut(&key) else {
            self.send(key.peer, Action::Cancel(key.id, Reset::Cancelled));
            return;
        };
        let SourcePhase::Subscribing(_, groups) = &mut source.phase else {
            return self.stop_source(key, Reset::InternalError, Done::InternalError);
        };
        if source.track != track {
            return self.stop_source(key, Reset::InternalError, Done::InternalError);
        }
        let Ok(mut state) = Snapshot::new(largest, properties, SubscriptionSettings::default())
        else {
            return self.malformed(&track);
        };
        state.groups = std::mem::take(groups);
        source.phase = SourcePhase::Established(state);
        self.accept_waiting(&track);
        self.connect(&track);
    }

    pub(in crate::session::objects) fn update_started(&mut self, key: Key, id: RequestId) {
        if let Some(Source {
            phase: SourcePhase::Established(state),
            ..
        }) = self.sources.get_mut(&key)
            && let Some(update) = &mut state.updating
            && update.id.is_none()
        {
            update.id = Some(id);
            if let Some(group) = update.change.new_group() {
                state.groups.sent(group);
            }
        }
    }

    pub(in crate::session::objects) fn update_accepted(
        &mut self,
        key: Key,
        id: RequestId,
        largest: Option<Location>,
    ) {
        let Some(Source {
            phase: SourcePhase::Established(state),
            ..
        }) = self.sources.get_mut(&key)
        else {
            return;
        };
        let Some(update) = state.updating.take_if(|update| update.id == Some(id)) else {
            return;
        };
        // A newer group may have arrived before this response. Only the
        // actual send records an outstanding request, never its ACK.
        self.source_state(key, largest, &update.change.parameters());
    }

    pub(in crate::session::objects) fn source_state(
        &mut self,
        key: Key,
        largest: Option<Location>,
        params: &[Param],
    ) {
        let Some(source) = self.sources.get_mut(&key) else {
            return;
        };
        let SourcePhase::Established(state) = &mut source.phase else {
            return;
        };
        if let Some(at) = largest {
            state.observe_largest(at);
        }
        for p in params {
            match p {
                Param::Paused(paused) => state.settings.paused = *paused,
                Param::LocationFilter(filter) => state.settings.filter = *filter,
                _ => {}
            }
        }
        let track = source.track.clone();
        self.refresh_discovery();
        self.accept_waiting(&track);
        self.connect(&track);
    }

    pub(in crate::session::objects) fn source_rejected(&mut self, key: Key, code: Code) {
        if code == Code::MalformedTrack {
            return self.malformed_source(key);
        }
        // REQUEST_ERROR and PUBLISH_DONE have distinct registries. Waiting
        // requests keep the original rejection. An established subscriber
        // sees a terminal reason only when its last usable source is lost.
        let reason = match code {
            Code::Unauthorized => Done::Unauthorized,
            Code::ExpiredAuthToken => Done::ExpiredAuthToken,
            Code::GoingAway => Done::GoingAway,
            Code::ExcessiveLoad => Done::ExcessiveLoad,
            _ => Done::InternalError,
        };
        self.remove_source(key, reason, code);
    }

    pub(super) fn reject_waiting(&mut self, track: &FullTrackName, code: Code) {
        let keys: Vec<_> = self
            .readers
            .iter()
            .filter_map(|(&key, reader)| {
                (reader.track == *track
                    && matches!(
                        reader.phase,
                        ReaderPhase::Waiting {
                            rendezvous: false,
                            ..
                        }
                    )
                    && !self.sources.iter().any(|(k, s)| {
                        s.track == *track && SourceScope::Subscriber(key).includes(*k)
                    })
                    && !self.opening.values().any(|o| {
                        o.peer != key.peer
                            && matches!(&o.purpose,
                    Purpose::Subscribe{track:name,..} if name == track)
                    }))
                .then_some(key)
            })
            .collect();
        for key in keys {
            self.readers.remove(&key);
            self.reject(key, None, code, "no upstream subscription");
        }
    }
}
