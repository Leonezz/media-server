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
        mut grant: Grant,
    ) {
        if !self.can_source(key.peer, &request.track) {
            return self.reject(key, None, Code::ExcessiveLoad, "publisher limit reached");
        }
        if let Some(expiry) = request.parameters.iter().find_map(|param| match param {
            Param::Expires(duration) => Deadline::now().checked_add(*duration),
            _ => None,
        }) {
            grant.expires_at = Some(grant.expires_at.map_or(expiry, |d| d.min(expiry)));
        }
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
            resuming: None,
        });
        self.connect(&track);
        self.refresh_discovery();
        self.accept_waiting(&track);
    }

    pub(super) fn connect(&mut self, track: &FullTrackName) {
        let mut peers = HashSet::new();
        let mut resume = Vec::new();
        for (key, source) in self.sources.iter_mut().filter(|(_, s)| s.track == *track) {
            peers.insert(key.peer);
            if let SourcePhase::Established(state) = &mut source.phase
                && !state.unrestricted()
                && state.resuming.is_none()
                && self
                    .readers
                    .iter()
                    .any(|(k, r)| r.track == *track && SourceScope::Subscriber(*k).includes(*key))
            {
                state.resuming = Some(Deadline::now() + TIMEOUT);
                resume.push(*key);
            }
        }
        for key in resume {
            self.send(key.peer, Action::Resume(key.id));
        }
        for opening in self.opening.values() {
            if matches!(&opening.purpose, Purpose::Subscribe {track:name,..} if name == track) {
                peers.insert(opening.peer);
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
                let priority = self
                    .readers
                    .iter()
                    .filter(|(key, reader)| key.peer != owner.peer && reader.track == *track)
                    .map(|(_, reader)| reader.priority)
                    .min()?;
                peers.insert(owner.peer);
                Some((owner, priority, grant))
            })
            .collect();
        for (owner, priority, grant) in publishers {
            if self.can_source(owner.peer, track) {
                self.start(
                    owner.peer,
                    Purpose::Subscribe {
                        owner,
                        grant,
                        track: track.clone(),
                    },
                    Start::Subscribe(track.clone(), priority),
                );
            }
        }
    }

    pub(in crate::session::objects) fn subscription_started(
        &mut self,
        owner: Key,
        track: FullTrackName,
        initial: Grant,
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
                phase: SourcePhase::Subscribing(Deadline::now() + TIMEOUT),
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
        if source.track != track || !matches!(source.phase, SourcePhase::Subscribing(_)) {
            return self.stop_source(key, Reset::InternalError, Done::InternalError);
        }
        let Ok(state) = Snapshot::new(largest, properties, SubscriptionSettings::default()) else {
            return self.malformed(&track);
        };
        source.phase = SourcePhase::Established(state);
        self.accept_waiting(&track);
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
        state.largest = state.largest.max(largest);
        for p in params {
            match p {
                Param::Paused(paused) => state.settings.paused = *paused,
                Param::LocationFilter(filter) => state.settings.filter = *filter,
                _ => {}
            }
        }
        if state.unrestricted() {
            state.resuming = None;
        }
        let track = source.track.clone();
        self.connect(&track);
        self.refresh_discovery();
        self.accept_waiting(&track);
    }

    pub(in crate::session::objects) fn source_rejected(&mut self, key: Key, code: Code) {
        if let Some(source) = self.sources.get(&key)
            && code == Code::MalformedTrack
        {
            let track = source.track.clone();
            return self.malformed(&track);
        }
        self.remove_source(key, Done::GoingAway, code);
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
