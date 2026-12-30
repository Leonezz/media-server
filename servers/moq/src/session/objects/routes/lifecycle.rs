//! A request's final event and its peer's teardown are idempotent. Releasing
//! one downstream never cancels a shared upstream still needed elsewhere.
use super::*;

impl Source {
    fn deadline(&self) -> Option<Deadline> {
        let transition = match &self.phase {
            SourcePhase::Confirming(_, deadline) | SourcePhase::Subscribing(deadline, _) => {
                Some(*deadline)
            }
            SourcePhase::Established(state) => {
                state.updating.as_ref().map(|update| update.deadline)
            }
        };
        self.grant.expires_at.into_iter().chain(transition).min()
    }
}

impl Reader {
    fn deadline(&self) -> Option<Deadline> {
        let transition = match self.phase {
            ReaderPhase::Waiting { deadline, .. } | ReaderPhase::Offered { deadline, .. } => {
                Some(deadline)
            }
            ReaderPhase::Active(_) => None,
        };
        self.grant.expires_at.into_iter().chain(transition).min()
    }
}

impl Router {
    pub(in crate::session::objects) fn next_deadline(&self) -> Deadline {
        self.opening
            .values()
            .filter_map(Opening::expires_at)
            .chain(self.sources.values().filter_map(Source::deadline))
            .chain(self.readers.values().filter_map(Reader::deadline))
            .chain(
                self.namespaces
                    .values()
                    .filter_map(|ns| ns.grant.expires_at),
            )
            .chain(self.watches.values().filter_map(Watch::deadline))
            .chain(self.history.values().map(History::deadline))
            .chain(self.lookups.values().map(Lookup::deadline))
            .min()
            .unwrap_or_else(|| Deadline::now() + TIMEOUT)
    }

    pub(in crate::session::objects) fn expire(&mut self, now: Deadline) {
        let due = |d: Option<Deadline>| d.is_some_and(|d| d <= now);
        let openings: Vec<_> = self
            .opening
            .iter_mut()
            .filter_map(|(&ticket, open)| {
                (due(open.expires_at()) && !open.withdraw_offer(Reset::DeliveryTimeout))
                    .then_some((ticket, open.peer))
            })
            .collect();
        for (ticket, peer) in openings {
            self.started(peer, ticket, None);
        }
        let expired: Vec<_> = self
            .namespaces
            .iter()
            .filter_map(|(&key, publication)| due(publication.grant.expires_at).then_some(key))
            .collect();
        for key in expired {
            self.send(key.peer, Action::Cancel(key.id, Reset::ExpiredAuthToken));
            self.retire(key, Done::ExpiredAuthToken);
        }
        let expired: Vec<_> = self
            .sources
            .iter()
            .filter_map(|(&key, source)| {
                due(source.deadline()).then_some((key, due(source.grant.expires_at)))
            })
            .collect();
        for (key, auth) in expired {
            if auth {
                self.stop_source(key, Reset::ExpiredAuthToken, Done::ExpiredAuthToken);
            } else {
                self.stop_source(key, Reset::DeliveryTimeout, Done::Expired);
            }
        }
        let expired: Vec<_> = self
            .readers
            .iter()
            .filter_map(|(&key, reader)| {
                let code = if due(reader.grant.expires_at) {
                    Done::ExpiredAuthToken
                } else {
                    Done::Expired
                };
                due(reader.deadline()).then_some((key, code))
            })
            .collect();
        for (key, code) in expired {
            self.remove_reader(key, code);
        }
        let expired: Vec<_> = self
            .watches
            .iter()
            .filter_map(|(&key, watch)| {
                due(watch.deadline()).then_some((key, due(watch.grant.expires_at)))
            })
            .collect();
        let refresh = !expired.is_empty();
        for (key, auth) in expired {
            if auth {
                self.send(key.peer, Action::EndDiscovery(key.id));
                self.retire(key, Done::ExpiredAuthToken);
            }
        }
        if refresh {
            self.refresh_discovery();
        }
        self.expire_history(now);
    }

    pub(in crate::session::objects) fn leave(&mut self, peer: PeerId) {
        let Some(reason) = self.peers.remove(&peer).map(|peer| peer.on_disconnect) else {
            return;
        };
        self.pending.retain(|k, p| {
            if k.peer != peer {
                return true;
            }
            p.task.abort();
            false
        });
        self.disconnect_history(peer);
        let openings: Vec<_> = self
            .opening
            .iter()
            .filter_map(|(&ticket, o)| (o.peer == peer).then_some(ticket))
            .collect();
        for ticket in openings {
            self.started(peer, ticket, None);
        }
        let keys: Vec<_> = self
            .readers
            .keys()
            .chain(self.watches.keys())
            .chain(self.namespaces.keys())
            .chain(self.sources.keys())
            .filter(|key| key.peer == peer)
            .copied()
            .collect();
        for key in keys {
            self.retire(key, reason);
        }
    }

    pub(in crate::session::objects) fn retire(&mut self, key: Key, code: Done) {
        self.cancel_admission(key);
        if self.watches.contains_key(&key) {
            self.remove_watch(key);
        }
        if self.namespaces.remove(&key).is_some() {
            let mut affected = HashSet::new();
            self.opening.retain(|_, open| {
                if let Purpose::Subscribe { owner, track, .. } = &open.purpose
                    && *owner == key
                {
                    affected.insert(track.clone());
                    return false;
                }
                true
            });
            // Withdrawal stops new routes. An established SUBSCRIBE has its
            // own credential and lifetime (§§4.1, 7.7), even if the last
            // announcement is withdrawn. An unconfirmed route may be replaced
            // by a second announcement for the same prefix.
            let pending: Vec<_> = self
                .sources
                .iter()
                .filter(|(_, s)| s.owner == Some(key) && !s.established())
                .map(|(&k, s)| (k, s.track.clone()))
                .collect();
            for (id, track) in pending {
                self.sources.remove(&id);
                self.send(id.peer, Action::Cancel(id.id, Reset::Cancelled));
                if !self.sources.values().any(|s| s.track == track) {
                    self.tracks.remove(&track);
                }
                affected.insert(track);
            }
            for track in affected {
                self.connect(&track);
                self.reject_waiting(&track, Code::Unavailable);
            }
            self.refresh_discovery();
        }
        if self.sources.contains_key(&key) {
            self.remove_source(key, code, Code::Unavailable);
        }
        if let Some(reader) = self.take_reader(key) {
            self.release_unused_sources(&reader.track);
        }
        self.cancel_history(key);
    }

    fn take_reader(&mut self, key: Key) -> Option<Reader> {
        let reader = self.readers.remove(&key)?;
        self.cancel_admission(key);
        let pending: Vec<_> = self
            .history
            .iter()
            .filter_map(|(&k, h)| (h.parent == Some(key)).then_some(k))
            .collect();
        for fill in pending {
            self.cancel_history(fill);
        }
        Some(reader)
    }

    fn release_unused_sources(&mut self, track: &FullTrackName) {
        // Only namespace-derived upstreams depend on remote demand. Direct
        // publications have their own lifetime, even on a self-subscription.
        let mut readers = self
            .readers
            .iter()
            .filter_map(|(key, reader)| (reader.track == *track).then_some(key.peer));
        let remaining = readers.next();
        if readers.any(|peer| Some(peer) != remaining) {
            return;
        }
        let unused = |peer| remaining.is_none_or(|reader| reader == peer);
        self.opening.retain(|_, o| {
            !matches!(&o.purpose, Purpose::Subscribe { track: name, .. } if name == track && unused(o.peer))
        });
        let sources: Vec<_> = self
            .sources
            .iter()
            .filter_map(|(&key, source)| {
                (source.track == *track && source.owner.is_some() && unused(key.peer))
                    .then_some(key)
            })
            .collect();
        for source in sources {
            self.stop_source(source, Reset::Cancelled, Done::InternalError);
        }
    }

    pub(in crate::session::objects) fn remove_reader(&mut self, key: Key, code: Done) {
        let Some(reader) = self.take_reader(key) else {
            return;
        };
        self.release_unused_sources(&reader.track);
        self.finish_reader(key, reader, code);
    }

    fn finish_reader(&self, key: Key, reader: Reader, code: Done) {
        match reader.phase {
            ReaderPhase::Waiting { .. } => {
                let error = match code {
                    Done::MalformedTrack => Code::MalformedTrack,
                    Done::ExpiredAuthToken => Code::ExpiredAuthToken,
                    Done::Expired => Code::Timeout,
                    _ => Code::Unavailable,
                };
                self.reject(key, None, error, "upstream unavailable");
            }
            ReaderPhase::Offered { .. } => {
                let reason = match code {
                    Done::ExcessiveLoad => Reset::ExcessiveLoad,
                    Done::Expired => Reset::DeliveryTimeout,
                    Done::ExpiredAuthToken => Reset::ExpiredAuthToken,
                    _ => Reset::Cancelled,
                };
                self.send(key.peer, Action::Cancel(key.id, reason));
            }
            ReaderPhase::Active(_) => {
                self.send(key.peer, Action::Done(key.id, code));
            }
        }
    }

    pub(super) fn stop_source(&mut self, key: Key, reset: Reset, code: Done) {
        if self.sources.contains_key(&key) {
            self.send(key.peer, Action::Cancel(key.id, reset));
            self.remove_source(key, code, Code::Unavailable);
        }
    }

    pub(super) fn remove_source(&mut self, key: Key, code: Done, rejection: Code) {
        let Some(source) = self.sources.remove(&key) else {
            return;
        };
        let was_established = source.established();
        let name = source.track;
        if let Some(track) = self.tracks.get(&name) {
            let now = Instant::now();
            for origin in track.streams.owned_by(key) {
                self.end_stream(&name, origin, None, Some(Reset::SessionClosed), now);
            }
        }
        let mut remaining = self.sources.values().filter(|s| s.track == name).peekable();
        if remaining.peek().is_none() {
            self.tracks.remove(&name);
        } else if was_established && !remaining.any(Source::established) {
            // A pending PUBLISH or SUBSCRIBE reserves a track slot but
            // cannot extend the lifetime of the previous publication.
            self.tracks.insert(name.clone(), Track::default());
        }
        self.reject_waiting(&name, rejection);
        let finished: Vec<_> = self
            .readers
            .iter()
            .filter_map(|(&k, reader)| {
                (reader.track == name
                    && !matches!(reader.phase, ReaderPhase::Waiting { .. })
                    && !self.sources.iter().any(|(other, s)| {
                        s.track == name
                            && s.established()
                            && SourceScope::Subscriber(k).includes(*other)
                    }))
                .then_some(k)
            })
            .collect();
        for reader in finished {
            self.remove_reader(reader, code);
        }
        if source.owner.is_none() {
            self.refresh_discovery();
        }
    }

    /// The upstream engine has already terminated this request. In particular,
    /// PUBLISH_DONE still owns its FIN and must not receive a second RESET.
    pub(in crate::session::objects) fn malformed_source(&mut self, key: Key) {
        if let Some(source) = self.sources.remove(&key) {
            self.invalidate_track(&source.track, Some(key.peer));
        }
    }

    pub(in crate::session::objects) fn malformed(&mut self, track: &FullTrackName) {
        self.invalidate_track(track, None);
    }

    /// §12.1. A publisher's explicit report identifies the affected peer.
    /// A conflict detected only in the merged timeline implicates all inputs.
    /// In both cases the cache and readers share the invalidated generation.
    pub(in crate::session::objects) fn invalidate_track(
        &mut self,
        track: &FullTrackName,
        publisher: Option<PeerId>,
    ) {
        let affected = |peer| publisher.is_none_or(|bad| peer == bad);
        self.malformed_history(track);
        self.opening.retain(|_, open| !match &open.purpose {
            Purpose::Offer { reader, .. } => reader.track == *track,
            Purpose::Withdrawn { track: name, .. } => name == track,
            Purpose::Subscribe { track: name, .. } => name == track && affected(open.peer),
            _ => false,
        });
        let sources: Vec<_> = self
            .sources
            .iter()
            .filter_map(|(&k, s)| (s.track == *track && affected(k.peer)).then_some(k))
            .collect();
        for source in sources {
            self.sources.remove(&source);
            self.send(
                source.peer,
                Action::Cancel(source.id, Reset::MalformedTrack),
            );
        }
        if self.sources.values().any(|source| source.track == *track) {
            self.tracks.insert(track.clone(), Track::default());
        } else {
            self.tracks.remove(track);
        }
        let readers: Vec<_> = self
            .readers
            .iter()
            .filter_map(|(&k, r)| (r.track == *track).then_some(k))
            .collect();
        for key in readers {
            if let Some(reader) = self.take_reader(key) {
                self.finish_reader(key, reader, Done::MalformedTrack);
            }
        }
        // Releasing the last source must not end another reader before
        // it gets its MALFORMED_TRACK indication.
        self.release_unused_sources(track);
        self.refresh_discovery();
    }
}
