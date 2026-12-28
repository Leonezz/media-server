//! SUBSCRIBE_TRACKS is a discovery request. Only a separately authorized
//! child can register a reader, and only REQUEST_OK transfers it to delivery.
use std::{
    collections::{HashMap, HashSet, VecDeque},
    future::poll_fn,
    task::Poll,
    time::Duration,
};

use moq_adapter::{
    codec_bridge::{supports_audio_codec, supports_video_codec},
    egress::{MoqStandardTrackKind as Kind, SubscriptionSettings},
};
use moq_formats::{
    primitives::{FullTrackName, RequestId, TrackAlias},
    transport::{
        error_codes::PublishDoneCode,
        messages::{RequestUpdateMessage, SubscribeTracksRequest},
        params::MessageParameter,
    },
};
use moq_proto::moqt_engine::MoqtSessionEngine;
use server_utils::auth::{AdmissionService, Grant};
use stream_center::events::{
    PrimaryCodecs, PublicationObservation, ResourceLifetime, SubscribeRequest,
};
use stream_center::stream_source::PlayProtocol;
use stream_types::{EndpointInfo, PublicationKey};
use tokio::{
    task::{AbortHandle, Id, JoinError, JoinSet},
    time::Instant,
};
use tokio_util::sync::ReusableBoxFuture;
use yams_diagnostics::log_task_exit;

use super::{
    AuthorizedInterest, Candidate, Candidates, Discovery, Interest, InterestKind, SessionBindings,
    play_intent, restrict_expiry,
};
use crate::session::{
    MAX_DERIVED_SUBSCRIPTIONS,
    binding::{
        admission::{register_reader, subscription_target},
        close_reader,
    },
    egress::{Egress, TrackStart, needs_source},
    timeline::{Selection, Timeline},
};

// Apply a single quota across outstanding and established child streams.
// Incomplete registrations have a separate task quota and a finite deadline.
const OFFER_TIMEOUT: Duration = Duration::from_secs(5);

// One full previous prefix can stay live while the current snapshot has
// its own candidate budget. Never evict a sent or skipped name to make room.
const MAX_PREVIOUS_GENERATIONS: usize = 32;

fn offer_deadline(grant: &Grant) -> Instant {
    let timeout = Instant::now() + OFFER_TIMEOUT;
    grant.expires_at.map_or(timeout, |until| timeout.min(until))
}

pub(super) struct TrackInterest {
    // Retain only parameters the PUBLISH grammar permits. In particular,
    // never send the subscriber's credential back on the child request.
    request: SubscribeTracksRequest,
    // §9.5.2: A prefix can change away and back while this source is alive.
    // Retain sent and skipped names until the corresponding generation closes.
    generations: HashMap<PublicationKey, Generation>,
}

struct Generation {
    lifetime: ResourceLifetime,
    seen: HashSet<Kind>,
    preparing: Option<Preparation>,
}

struct Preparation {
    task: AbortHandle,
    children: Vec<(Kind, Grant)>,
}

impl Generation {
    fn known(&self, kind: Kind) -> bool {
        self.seen.contains(&kind)
            || self
                .preparing
                .as_ref()
                .is_some_and(|pending| pending.children.iter().any(|(track, _)| *track == kind))
    }

    fn stop_preparing(&mut self) {
        if let Some(preparing) = self.preparing.take() {
            preparing.task.abort();
        }
    }
}

impl Drop for Generation {
    fn drop(&mut self) {
        self.stop_preparing();
    }
}

impl Candidate {
    fn name(&self, kind: Kind) -> FullTrackName {
        FullTrackName::new(self.namespace.clone(), kind.track_name())
    }

    fn offer_codecs(&self, session: &str) -> Option<PrimaryCodecs> {
        if self.grant.is_expired()
            || !self.source.lifetime.is_active()
            || self.source.is_published_by(session)
        {
            return None;
        }
        Some(self.source.tracks.current()?.codecs)
    }
}

impl TrackInterest {
    pub(super) fn new(mut request: SubscribeTracksRequest, scope: &AuthorizedInterest) -> Self {
        request.namespace_prefix = scope.namespace.clone();
        request.parameters.retain(|p| {
            matches!(
                p,
                MessageParameter::ObjectDeliveryTimeout(_)
                    | MessageParameter::SubgroupDeliveryTimeout(_)
                    | MessageParameter::Paused(_)
                    | MessageParameter::SubscriberPriority(_)
                    | MessageParameter::LocationFilter(_)
                    | MessageParameter::GroupOrder(_)
                    | MessageParameter::FillParameters(_)
                    | MessageParameter::IncludeProperties(_)
            )
        });
        Self {
            request,
            generations: HashMap::new(),
        }
    }

    pub(super) fn update(&mut self, scope: &AuthorizedInterest, update: &RequestUpdateMessage) {
        self.request.namespace_prefix = scope.namespace.clone();
        for p in &update.parameters {
            if matches!(p, MessageParameter::Paused(_)) {
                self.request
                    .parameters
                    .retain(|old| !matches!(old, MessageParameter::Paused(_)));
                self.request.parameters.push(p.clone());
            }
        }
    }

    pub(super) fn history_fits(&self, current: &[PublicationObservation]) -> bool {
        if self.generations.len() <= MAX_PREVIOUS_GENERATIONS {
            return true;
        }
        // Count only generations retained outside the incoming snapshot.
        // Pending preparations without a sent name are cancelled on removal.
        let selected: HashSet<_> = current.iter().map(|source| &source.key).collect();
        self.generations
            .iter()
            .filter(|(key, generation)| {
                !generation.seen.is_empty()
                    && generation.lifetime.is_active()
                    && !selected.contains(*key)
            })
            .count()
            <= MAX_PREVIOUS_GENERATIONS
    }

    pub(super) fn retain_preparing(&mut self, candidates: &Candidates) {
        self.generations.retain(|key, generation| {
            if !generation.lifetime.is_active() {
                return false;
            }
            if !candidates.contains_key(key) {
                generation.stop_preparing();
            }
            generation.preparing.is_some() || !generation.seen.is_empty()
        });
    }

    // Neither the parent's namespace grant nor a track's live grant implies
    // authorization for any historical selection.
    fn authorize(
        &self,
        auth: &AdmissionService,
        candidate: &Candidate,
        kind: Kind,
    ) -> Option<Grant> {
        let settings = SubscriptionSettings::from_parameters(&self.request.parameters);
        self.authorize_settings(auth, candidate, kind, settings)
    }

    fn authorize_settings(
        &self,
        auth: &AdmissionService,
        candidate: &Candidate,
        kind: Kind,
        settings: SubscriptionSettings,
    ) -> Option<Grant> {
        let (_, operation, fill) = subscription_target(
            &candidate.name(kind),
            settings,
            self.request.fill_parameters(),
        )
        .ok()?;
        let mut grant = candidate.grant.clone();
        let play = play_intent(candidate.source.key.stream_id.clone());
        let mut meta = candidate.meta.clone();
        for action in [Some(operation), fill].into_iter().flatten() {
            meta.moq.as_mut()?.operation = action;
            let fresh = auth.reauthorize_moq_play(&meta, &play, &grant).ok()?;
            if fresh.subject != grant.subject
                || fresh.attributes != grant.attributes
                || fresh.is_expired()
            {
                return None;
            }
            restrict_expiry(&mut grant, &fresh);
        }
        (!grant.is_expired()).then_some(grant)
    }

    fn issue(
        &self,
        moqt: &mut MoqtSessionEngine,
        name: FullTrackName,
        kind: Kind,
        timeline: &Timeline,
    ) -> Option<TrackStart> {
        let snapshot = timeline.snapshot(kind, Selection::Status).ok()?;
        let mut parameters = self.request.parameters.clone();
        parameters.retain(|p| !matches!(p, MessageParameter::IncludeProperties(_)));
        parameters.push(MessageParameter::SubscribeTracksId(self.request.request_id));
        if let Some(largest) = snapshot.largest {
            parameters.push(MessageParameter::LargestObject(largest));
        }
        let settings = SubscriptionSettings::from_parameters(&parameters);
        let fill = settings.fill(self.request.fill_parameters());
        let properties = kind.track_properties(self.request.include_properties());
        let (id, alias) = moqt
            .send_publish(name.clone(), parameters, properties)
            .ok()?;
        Some(TrackStart {
            id,
            name,
            alias,
            kind,
            settings,
            fill,
            snapshot,
        })
    }
}

fn available(codecs: PrimaryCodecs, kind: Kind) -> bool {
    let video = codecs.video.is_some_and(supports_video_codec);
    let audio = codecs.audio.is_some_and(supports_audio_codec);
    match kind {
        Kind::Catalog => video || audio,
        Kind::Video => video,
        Kind::Audio => audio,
    }
}

pub(in crate::session) struct PreparedOffers {
    parent: RequestId,
    publication: PublicationKey,
    timeline: Option<Timeline>,
}

struct Offer {
    parent: RequestId,
    reader: Egress,
    start: TrackStart,
    deadline: Instant,
}

struct Active {
    id: RequestId,
    reader: Egress,
    wake: ReusableBoxFuture<'static, ()>,
}

impl Active {
    fn new(id: RequestId, reader: Egress) -> Self {
        let wake = ReusableBoxFuture::new(reader.timeline.notification());
        Self { id, reader, wake }
    }
}

#[derive(Default)]
pub(super) struct Offers {
    preparing: JoinSet<PreparedOffers>,
    pending: HashMap<RequestId, Offer>,
    // A ready reader moves to the back after one bounded delivery batch.
    active: VecDeque<Active>,
}

impl Offers {
    pub(super) fn is_empty(&self) -> bool {
        self.active.is_empty() && self.pending.is_empty()
    }

    fn full(&self) -> bool {
        self.active.len() + self.pending.len() >= MAX_DERIVED_SUBSCRIPTIONS
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        self.pending
            .values()
            .map(|o| o.deadline)
            .chain(self.active.iter().filter_map(|c| c.reader.grant.expires_at))
            .min()
    }

    pub(super) fn expire(&mut self, moqt: &mut MoqtSessionEngine) {
        let now = Instant::now();
        self.pending.retain(|id, offer| {
            if offer.deadline > now {
                return true;
            }
            moqt.cancel_request(*id);
            false
        });
        self.active.retain_mut(|c| {
            if !c.reader.grant.is_expired() {
                return true;
            }
            c.reader.finish(moqt, PublishDoneCode::ExpiredAuthToken);
            false
        });
    }

    pub(super) fn withdraw(
        &mut self,
        moqt: &mut MoqtSessionEngine,
        parent: RequestId,
        keep: Option<&Candidates>,
    ) {
        self.pending.retain(|id, offer| {
            if offer.parent != parent
                || keep
                    .and_then(|candidates| candidates.get(offer.reader.timeline.publication()))
                    .is_some_and(|candidate| {
                        !candidate.grant.is_expired()
                            && candidate.source.lifetime.is_active()
                            && candidate
                                .source
                                .tracks
                                .current()
                                .is_some_and(|s| available(s.codecs, offer.start.kind))
                    })
            {
                return true;
            }
            moqt.cancel_request(*id);
            false
        });
    }

    pub(super) fn cancel(&mut self, id: RequestId) {
        self.pending.remove(&id);
        self.active.retain(|c| c.id != id);
    }

    pub(super) async fn shutdown(&mut self, session: &str) {
        self.preparing.abort_all();
        while let Some(result) = self.preparing.join_next().await {
            if let Err(error) = result
                && !error.is_cancelled()
            {
                log_task_exit!("moq.offer", &error);
            }
        }
        for (_, offer) in self.pending.drain() {
            close_reader(offer.reader, session).await;
        }
        for active in self.active.drain(..) {
            close_reader(active.reader, session).await;
        }
    }
}

pub(in crate::session) enum Progress {
    Prepared(Result<(Id, PreparedOffers), JoinError>),
    Deliver(RequestId),
}

impl Offers {
    pub(super) async fn next(&mut self) -> Progress {
        let active = &mut self.active;
        let ready = poll_fn(|cx| {
            for c in active.iter_mut() {
                if !c.reader.is_ended() && c.wake.poll(cx).is_ready() {
                    return Poll::Ready(c.id);
                }
            }
            Poll::Pending
        });
        tokio::select! {
            id = ready => Progress::Deliver(id),
            Some(result) = self.preparing.join_next_with_id(), if !self.preparing.is_empty() => Progress::Prepared(result),
        }
    }
}

impl Discovery {
    pub(in crate::session::binding) fn child(&self, id: RequestId) -> Option<&Egress> {
        self.offers
            .active
            .iter()
            .find(|c| c.id == id)
            .map(|c| &c.reader)
    }

    pub(in crate::session::binding) fn readers(&self) -> impl Iterator<Item = &Egress> {
        self.offers.active.iter().map(|c| &c.reader)
    }

    pub(in crate::session::binding) fn rejected(&mut self, id: RequestId) -> bool {
        self.offers.pending.remove(&id).is_some()
    }

    // A REQUEST_UPDATE or a delivery wake advances the same reader, including
    // the end-of-source case in which an already received update must finish.
    pub(in crate::session::binding) fn with_child<T>(
        &mut self,
        id: RequestId,
        run: impl FnOnce(&mut Egress) -> T,
    ) -> Option<T> {
        let index = self.offers.active.iter().position(|c| c.id == id)?;
        let mut child = self.offers.active.remove(index)?;
        let value = run(&mut child.reader);
        if child.reader.is_subscribed(id) {
            if !child.reader.is_ended() {
                child.wake.set(child.reader.timeline.notification());
            }
            self.offers.active.push_back(child);
        }
        Some(value)
    }
}

impl Interest {
    fn revoke_offers(
        &mut self,
        moqt: &mut MoqtSessionEngine,
        offers: &mut Offers,
        publication: &PublicationKey,
    ) {
        let InterestKind::Tracks(tracks) = &mut self.kind else {
            unreachable!("track offer without a track interest")
        };
        self.candidates.remove(publication);
        self.revoked.insert(publication.clone());
        tracks.retain_preparing(&self.candidates);
        offers.withdraw(moqt, tracks.request.request_id, Some(&self.candidates));
    }
}

impl SessionBindings {
    // Re-check the exact publication before registration and again at commit.
    // No source acquisition is allowed. A missing publication stays passive.
    pub(super) fn watch_tracks(
        &mut self,
        moqt: &mut MoqtSessionEngine,
        tracks: &mut TrackInterest,
        candidates: &Candidates,
    ) -> bool {
        let parent = tracks.request.request_id;
        tracks.retain_preparing(candidates);
        let offers = &mut self.discovery.offers;
        offers.withdraw(moqt, parent, Some(candidates));
        for (key, candidate) in candidates {
            let Some(codecs) = candidate.offer_codecs(&self.session_id) else {
                continue;
            };
            let previous = tracks.generations.get(key);
            let children: Vec<_> = [Kind::Catalog, Kind::Video, Kind::Audio]
                .into_iter()
                .filter(|kind| available(codecs, *kind) && previous.is_none_or(|g| !g.known(*kind)))
                .filter_map(|kind| Some((kind, tracks.authorize(&self.auth, candidate, kind)?)))
                .collect();
            if children.is_empty() {
                continue;
            }
            let generation = tracks
                .generations
                .entry(key.clone())
                .or_insert_with(|| Generation {
                    lifetime: candidate.source.lifetime.clone(),
                    seen: HashSet::new(),
                    preparing: None,
                });
            if let Some(preparing) = &mut generation.preparing {
                // Newly available tracks can share this generation's in-flight
                // registration. Other generations keep their own task and cursor.
                preparing.children.extend(children);
                continue;
            }
            if offers.full() || offers.preparing.len() >= MAX_DERIVED_SUBSCRIPTIONS {
                for (kind, grant) in children {
                    if grant.is_expired() || !generation.lifetime.is_active() {
                        continue;
                    }
                    if !moqt.send_publish_skipped(parent, &candidate.name(kind)) {
                        return false;
                    }
                    generation.seen.insert(kind);
                }
                continue;
            }

            let publication = key.clone();
            let namespace = candidate.namespace.clone();
            let mut request = SubscribeRequest::same_publication(
                PlayProtocol::MoQ,
                publication.clone(),
                play_intent(publication.stream_id.clone()).options,
            );
            request.endpoint =
                EndpointInfo::new(candidate.meta.session_id.clone(), candidate.meta.peer_addr);
            request.attributes = candidate.grant.attributes.clone();
            let center = self.center.clone();
            let playback = self.playback.clone();
            let timelines = self.timelines.clone();
            // Registration belongs to the publication and inherits the
            // parent deadline. Check each child's own grant at handoff.
            let deadline = offer_deadline(&candidate.grant);
            let task = offers.preparing.spawn(async move {
                let timeline = tokio::time::timeout_at(
                    deadline,
                    register_reader(&playback, &center, request, &timelines, &namespace),
                )
                .await
                .ok()
                .and_then(Result::ok);
                PreparedOffers {
                    parent,
                    publication,
                    timeline,
                }
            });
            generation.preparing = Some(Preparation { task, children });
        }
        true
    }

    pub(super) fn on_progress(&mut self, moqt: &mut MoqtSessionEngine, progress: Progress) {
        let (task, prepared) = match progress {
            Progress::Deliver(id) => {
                self.discovery.with_child(id, |reader| {
                    reader.dispatch_pending(moqt, self.obs.as_ref())
                });
                return;
            }
            Progress::Prepared(Err(error)) => {
                if !error.is_cancelled() {
                    log_task_exit!("moq.offer", &error);
                    moqt.close_session("publication preparation failed");
                }
                return;
            }
            Progress::Prepared(Ok(item)) => item,
        };
        let PreparedOffers {
            parent,
            publication,
            timeline,
        } = prepared;
        let Some(interest) = self.discovery.interests.get_mut(&parent) else {
            return;
        };
        let InterestKind::Tracks(tracks) = &mut interest.kind else {
            return;
        };
        let Some(Preparation { children, .. }) = tracks
            .generations
            .get_mut(&publication)
            .and_then(|g| g.preparing.take_if(|p| p.task.id() == task))
        else {
            return; // The active prefix, policy or generation has changed.
        };
        let scope = &mut interest.scope;
        if !moqt.peer_request_active(parent) || !scope.renew(&self.auth) {
            self.discovery.finish(moqt, parent);
            return;
        }
        let Some(candidate) = interest.candidates.get_mut(&publication) else {
            return;
        };
        let offers = &mut self.discovery.offers;
        if !candidate.renew(scope, &self.auth) {
            interest.revoke_offers(moqt, offers, &publication);
            return;
        }
        let Some(codecs) = candidate.offer_codecs(&self.session_id) else {
            return;
        };
        for (kind, mut grant) in children {
            if !available(codecs, kind) || grant.is_expired() {
                continue;
            }
            let Some(fresh) = tracks.authorize(&self.auth, candidate, kind) else {
                continue;
            };
            restrict_expiry(&mut grant, &fresh);
            if grant.is_expired() || !candidate.source.lifetime.is_active() {
                continue;
            }
            tracks
                .generations
                .get_mut(&publication)
                .expect("preparation owner")
                .seen
                .insert(kind);
            let published = timeline
                .as_ref()
                .filter(|t| t.publication() == &publication && !offers.full())
                .and_then(|timeline| {
                    tracks
                        .issue(moqt, candidate.name(kind), kind, timeline)
                        .map(|start| (timeline, start))
                });
            let Some((timeline, start)) = published else {
                if !moqt.send_publish_skipped(parent, &candidate.name(kind)) {
                    self.discovery.finish(moqt, parent);
                    return;
                }
                continue;
            };
            timeline.claim();
            let reader = Egress::new(timeline.reader_at(&start.snapshot), grant);
            let deadline = offer_deadline(&reader.grant);
            offers.pending.insert(
                start.id,
                Offer {
                    parent,
                    reader,
                    start,
                    deadline,
                },
            );
        }
    }

    pub(in crate::session::binding) fn accept_offer(
        &mut self,
        moqt: &mut MoqtSessionEngine,
        id: RequestId,
        track: FullTrackName,
        alias: TrackAlias,
    ) {
        let Some(Offer {
            parent,
            mut reader,
            mut start,
            deadline,
        }) = self.discovery.offers.pending.remove(&id)
        else {
            return; // A cancelled offer cannot be resurrected by a delayed OK.
        };
        let finish = |moqt: &mut MoqtSessionEngine, code| {
            moqt.abort_fill(id);
            moqt.finish_subscription(id, code);
        };
        if track != start.name || alias != start.alias || deadline <= Instant::now() {
            finish(moqt, PublishDoneCode::Expired);
            return;
        }
        let Some(interest) = self.discovery.interests.get_mut(&parent) else {
            finish(moqt, PublishDoneCode::GoingAway);
            return;
        };
        let InterestKind::Tracks(tracks) = &interest.kind else {
            unreachable!()
        };
        let publication = reader.timeline.publication();
        let Some(candidate) = interest.candidates.get_mut(publication) else {
            finish(moqt, PublishDoneCode::TrackEnded);
            return;
        };
        if !candidate
            .offer_codecs(&self.session_id)
            .is_some_and(|codecs| available(codecs, start.kind))
        {
            finish(moqt, PublishDoneCode::TrackEnded);
            return;
        }
        if !interest.scope.renew(&self.auth) {
            finish(moqt, PublishDoneCode::Unauthorized);
            self.discovery.finish(moqt, parent);
            return;
        }
        if !candidate.renew(&interest.scope, &self.auth) {
            finish(moqt, PublishDoneCode::Unauthorized);
            interest.revoke_offers(moqt, &mut self.discovery.offers, publication);
            return;
        }
        // A parent PAUSED update affects only future PUBLISHes. The
        // acknowledgment still commits the original live and Fill selections.
        let Some(grant) =
            tracks.authorize_settings(&self.auth, candidate, start.kind, start.settings)
        else {
            finish(moqt, PublishDoneCode::Unauthorized);
            return;
        };
        restrict_expiry(&mut reader.grant, &grant);
        let source = if !needs_source(start.settings.filter) {
            None
        } else if let Some(held) = self.retained_source(reader.timeline.publication()) {
            Some(held)
        } else if let Ok(source) = reader.live_source(&self.playback) {
            source
        } else {
            finish(moqt, PublishDoneCode::GoingAway);
            return;
        };
        if let Some(fill) = start.fill {
            reader
                .timeline
                .resume_fill(start.kind, fill.filter, &mut start.snapshot);
        }
        reader.start(moqt, start);
        reader.attach_source(source);
        self.discovery
            .offers
            .active
            .push_back(Active::new(id, reader));
    }
}
