//! Admission runs off the UDP loop. The completion applies only to the
//! original peer and request, and only while its parent is still active.
use super::*;

impl Router {
    pub(super) fn reject(&self, key: Key, parent: Option<Key>, code: Code, reason: &'static str) {
        self.send(
            key.peer,
            Action::Reject(key.id, parent.map(|p| p.id), code, reason),
        );
    }

    fn denied(&mut self, key: Key, parent: Option<Key>, rejection: Rejection) {
        self.reject(key, parent, rejection.code, rejection.phrase);
        if let Some(parent) = parent {
            // A rejected update terminates this request, including derived
            // routes. A subsequent RESET must not resurrect its old grant.
            self.retire(parent, Done::UpdateFailed);
        }
    }

    fn parent(&self, key: Key) -> Option<Parent<'_>> {
        if let Some(reader) = self.readers.get(&key) {
            Some(Parent::Subscription {
                track: &reader.track,
                settings: reader.settings,
                grant: &reader.grant,
            })
        } else {
            self.watches.get(&key).map(|watch| Parent::Discovery {
                namespace: &watch.namespace,
                tracks: watch.tracks,
                grant: &watch.grant,
            })
        }
    }

    fn begin(&mut self, key: Key, mut event: Box<Event>) {
        let parent = match &*event {
            Event::SubscriptionUpdated { request_id, .. }
            | Event::Discovery(DiscoveryEvent::DiscoveryUpdated { request_id, .. }) => Some(Key {
                peer: key.peer,
                id: *request_id,
            }),
            _ => None,
        };
        if self.admissions.len() >= MAX_PENDING
            || self.pending.keys().filter(|k| k.peer == key.peer).count() >= MAX_REQUESTS
        {
            return self.denied(
                key,
                parent,
                Rejection::new(Code::ExcessiveLoad, "relay admission full"),
            );
        }
        let peer = &self.peers[&key.peer];
        let admission = match Admission::prepare(
            &mut event,
            peer.addr,
            &peer.session_id,
            parent.and_then(|p| self.parent(p)),
        ) {
            Ok(admission) => admission,
            Err(error) => return self.denied(key, parent, error),
        };
        let auth = self.auth.clone();
        let deadline = Deadline::now() + TIMEOUT;
        let task = self.admissions.spawn(async move {
            let result = time::timeout_at(deadline, admission.authorize(&auth))
                .await
                .unwrap_or_else(|_| Err(Rejection::new(Code::Timeout, "admission timed out")));
            (key, event, result)
        });
        self.pending.insert(key, Pending { task, parent });
    }

    pub(super) fn authorized(
        &mut self,
        task: Id,
        key: Key,
        event: Event,
        result: RequestResult<Grant>,
    ) {
        if self.pending.get(&key).is_none_or(|p| p.task.id() != task) {
            return;
        }
        let pending = self.pending.remove(&key).expect("matched admission");
        if !self.peers.contains_key(&key.peer)
            || pending.parent.is_some_and(|p| self.parent(p).is_none())
        {
            return;
        }
        let grant = match result {
            Ok(grant) if !grant.is_expired() => grant,
            Ok(_) => {
                return self.denied(
                    key,
                    pending.parent,
                    Rejection::new(Code::ExpiredAuthToken, "grant expired"),
                );
            }
            Err(error) => return self.denied(key, pending.parent, error),
        };
        match event {
            Event::PublishNamespaceRequested { request, .. } => {
                self.namespace(key, request.namespace, grant)
            }
            Event::PublishRequested { request, .. } => self.publish(key, request, grant),
            Event::SubscribeRequested { request, .. } => self.subscribe(key, request, grant),
            Event::SubscriptionUpdated { request_id, update } => self.update(
                Key {
                    peer: key.peer,
                    id: request_id,
                },
                update,
                grant,
            ),
            Event::Discovery(event) => self.discovery(key, event, grant),
            Event::FetchRequested { request, .. } => self.fetch(key, request, grant),
            Event::TrackStatusRequested { request, .. } => self.status(key, request, grant),
            _ => unreachable!("only request events enter admission"),
        }
    }

    pub(super) fn event(&mut self, peer: PeerId, event: Box<Event>) {
        if let Some((id, _)) = request(&event) {
            return self.begin(Key { peer, id }, event);
        }
        let key = |id| Key { peer, id };
        match *event {
            Event::ServerSubscribeAccepted {
                request_id,
                track,
                largest_object,
                track_properties,
                ..
            } => self.connected(key(request_id), track, largest_object, track_properties),
            Event::PublishAccepted { request_id, .. } => self.offer_accepted(key(request_id)),
            Event::PublishDone {
                request_id,
                status_code: Done::MalformedTrack,
                ..
            }
            | Event::Object {
                request_id,
                event: ObjectEvent::MalformedTrack,
            } if self.sources.contains_key(&key(request_id)) => {
                self.malformed_source(key(request_id))
            }
            Event::PublishDone {
                request_id,
                status_code,
                ..
            } => self.retire(key(request_id), status_code),
            Event::RequestCancelled { request_id } => {
                if let Some(owner) = self.peers.get(&peer) {
                    self.retire(key(request_id), owner.on_disconnect);
                }
            }
            Event::RequestRejected {
                request_id,
                error_code,
                ..
            } if self.sources.contains_key(&key(request_id)) => {
                self.source_rejected(key(request_id), error_code)
            }
            Event::RequestRejected { request_id, .. }
                if self.readers.contains_key(&key(request_id)) =>
            {
                // A rejected offer never established a subscriber.
                self.retire(key(request_id), Done::InternalError)
            }
            Event::PublishStateNotified { request_id, state } => {
                self.source_state(key(request_id), state.largest_object(), &state.parameters)
            }
            Event::RequestUpdated {
                request_id,
                update_id,
                largest_object,
            } => self.update_accepted(key(request_id), update_id, largest_object),
            Event::Object { request_id, event } if self.sources.contains_key(&key(request_id)) => {
                self.receive(key(request_id), event)
            }
            Event::FillAborted { request_id, .. } => self.cancel_history(key(request_id)),
            Event::TrackStatusReceived { request_id, .. }
            | Event::RequestRejected { request_id, .. }
            | Event::FetchAccepted { request_id, .. }
            | Event::FetchStreamFinished { request_id }
            | Event::Object { request_id, .. } => self.history_event(key(request_id), *event),
            Event::RequestGoaway { request_id, .. } => {
                let upstream = key(request_id);
                if self.sources.contains_key(&upstream) || self.readers.contains_key(&upstream) {
                    self.send(peer, Action::Cancel(request_id, Reset::GoingAway));
                    self.retire(upstream, Done::GoingAway)
                } else {
                    self.history_goaway(upstream)
                }
            }
            Event::GoawayReceived { .. } => {
                // The engine has closed local request credit. Continue to
                // route objects and explicit completions while draining.
                if let Some(owner) = self.peers.get_mut(&peer) {
                    owner.on_disconnect = Done::GoingAway;
                }
            }
            Event::InboundDataReset { .. }
            | Event::Discovery(_)
            | Event::PublishNamespaceAccepted { .. }
            | Event::SetupCompleted { .. } => {}
            Event::InboundObject { .. } | Event::InboundFetchObject { .. } => {
                unreachable!("opaque listener received an MSF event")
            }
            Event::PublishNamespaceRequested { .. }
            | Event::PublishRequested { .. }
            | Event::SubscribeRequested { .. }
            | Event::FetchRequested { .. }
            | Event::TrackStatusRequested { .. }
            | Event::SubscriptionUpdated { .. } => unreachable!("unclassified request"),
        }
    }

    pub(super) fn started(&mut self, peer: PeerId, ticket: Ticket, id: Option<RequestId>) {
        let Some(open) = self.opening.remove(&ticket).filter(|o| o.peer == peer) else {
            if let Some(id) = id {
                self.send(peer, Action::Cancel(id, Reset::Cancelled));
            }
            return;
        };
        let key = id.map(|id| Key { peer, id });
        match open.purpose {
            Purpose::Subscribe {
                owner,
                track,
                grant,
                groups,
            } => self.subscription_started(owner, track, grant, groups, key),
            Purpose::Offer { watch, reader } => {
                if let Some(key) = key {
                    if self.watches.contains_key(&watch)
                        && !reader.grant.is_expired()
                        && self.snapshot(peer, &reader.track).is_some()
                    {
                        self.readers.insert(key, *reader);
                    } else {
                        self.send(peer, Action::Cancel(key.id, Reset::Cancelled));
                    }
                } else if self.watches.contains_key(&watch) {
                    self.send_until(
                        peer,
                        Action::Skipped(watch.id, reader.track),
                        reader.grant.expires_at,
                    );
                }
            }
            Purpose::Withdrawn {
                watch,
                track,
                expires_at,
                reason,
            } => {
                if let Some(key) = key {
                    self.send(peer, Action::Cancel(key.id, reason));
                } else if self.watches.contains_key(&watch) {
                    self.send_until(peer, Action::Skipped(watch.id, track), expires_at);
                }
            }
            Purpose::Fetch(caller) | Purpose::Status(caller) => self.history_started(caller, key),
        }
    }

    pub(super) fn cancel_admission(&mut self, key: Key) {
        self.pending.retain(|&id, pending| {
            if id == key || pending.parent == Some(key) {
                pending.task.abort();
                false
            } else {
                true
            }
        });
    }
}
