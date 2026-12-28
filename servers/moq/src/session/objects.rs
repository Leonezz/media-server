//! Opaque MOQT listener. One router owns the routing table and caches for
//! this port. Each session retains sole ownership of its transport engine.
//! Nothing on this path is converted to a media frame or a text stream name.
mod admission;
mod cache;
mod delivery;
mod discovery;
mod fetch;
mod history;
mod requests;
mod routes;

use std::{
    collections::{HashMap, HashSet},
    net::SocketAddr,
    num::NonZeroUsize,
    ops::ControlFlow,
    sync::{Arc, Weak},
    time::{Duration, Instant},
};

use moq_adapter::egress::{FillSettings, SubscriptionRange, SubscriptionSettings};
use moq_formats::{
    primitives::{
        FullTrackName, Location, RequestId, SubscriberPriority, TrackAlias, TrackNamespace,
    },
    transport::{
        data_streams::FetchRangeKind,
        error_codes::{
            PublishDoneCode as Done, RequestErrorCode as Code, StreamResetErrorCode as Reset,
        },
        kvp::RawKeyValuePair,
        params::{GroupOrder, LocationFilter, MessageParameter as Param, TrackPropertySummary},
    },
};
use moq_proto::moqt_engine::{
    DiscoveryEvent, MoqtSessionEngine as Engine, MoqtSessionEvent as Event, ObjectEvent,
    OutboundSubgroupKey,
};
use server_utils::auth::{AdmissionService, Grant};
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore, mpsc},
    task::{AbortHandle, Id, JoinSet},
    time::{self, Instant as Deadline},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use self::{
    admission::{Admission, Candidate, Parent, authorize_candidate},
    cache::Cache,
    delivery::{Action, Start},
    discovery::Watch,
    fetch::{History, Lookup},
    routes::{OfferBudget, Publication, Reader, Source, Track},
};
use super::binding::{Rejection, RequestResult, request};
use crate::obs::MoqSessionObs;

const MAX_REQUESTS: usize = 32;
const MAX_TRACKS: usize = 128;
const MAX_PENDING: usize = 256;
const MAX_ROUTES: usize = 1024;
const COMMANDS: usize = 512;
const OUTBOX: usize = 128;
const COMMAND_BYTES: usize = 32 * 1024 * 1024;
const OUTBOX_BYTES: usize = 16 * 1024 * 1024;
const TIMEOUT: Duration = Duration::from_secs(5);

type PeerId = Uuid;
type Ticket = Uuid;
type Properties = Vec<RawKeyValuePair>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Key {
    peer: PeerId,
    id: RequestId,
}

struct Peer {
    addr: SocketAddr,
    session_id: String,
    out: mpsc::Sender<Envelope<Action>>,
    budget: Arc<Semaphore>,
    offers: OfferBudget,
    history_flights: HashMap<RequestId, Weak<fetch::Flight>>,
    // MOQT-23 §§9.2, 12.4. GOAWAY drains the connection. It is a
    // fallback reason on loss, never an immediate subscription end.
    on_disconnect: Done,
    stop: CancellationToken,
}

impl Peer {
    fn send_until(&self, action: Action, expiry: Option<Deadline>) -> bool {
        if self.stop.is_cancelled() {
            return false;
        }
        let bytes = action.bytes();
        if let Ok(bytes) = u32::try_from(bytes)
            && let Ok(permit) = self.budget.clone().try_acquire_many_owned(bytes)
            && self
                .out
                .try_send(Envelope {
                    value: action,
                    expiry,
                    _bytes: permit,
                })
                .is_ok()
        {
            return true;
        }
        // A missing stream fragment cannot be hidden behind a successful FIN.
        // Isolate the saturated peer and let its prepaid leave release routes.
        self.stop.cancel();
        false
    }
}

struct Envelope<T> {
    value: T,
    expiry: Option<Deadline>,
    _bytes: OwnedSemaphorePermit,
}

enum Command {
    Event(Box<Event>),
    Started {
        ticket: Ticket,
        id: Option<RequestId>,
    },
    UpdateStarted {
        request_id: RequestId,
        update_id: RequestId,
    },
    Confirmed(RequestId),
    Retired(RequestId, Done),
}

enum Input {
    Command(PeerId, Envelope<Command>, OwnedSemaphorePermit),
    Leave(PeerId),
}

struct Opening {
    peer: PeerId,
    deadline: Deadline,
    purpose: Purpose,
}

impl Opening {
    fn expires_at(&self) -> Option<Deadline> {
        (!matches!(self.purpose, Purpose::Withdrawn { .. })).then_some(self.deadline)
    }

    /// Until the session consumes Start, only it knows whether a PUBLISH
    /// was issued. Retain its bounded ticket but release all queued media.
    fn withdraw_offer(&mut self, reason: Reset) -> bool {
        let Purpose::Offer { watch, reader } = &self.purpose else {
            return false;
        };
        self.purpose = Purpose::Withdrawn {
            watch: *watch,
            track: reader.track.clone(),
            expires_at: reader.grant.expires_at,
            reason,
        };
        true
    }
}

enum Purpose {
    Subscribe {
        owner: Key,
        track: FullTrackName,
        grant: Grant,
        groups: routes::GroupRequests,
    },
    Offer {
        watch: Key,
        reader: Box<Reader>,
    },
    Withdrawn {
        watch: Key,
        track: FullTrackName,
        expires_at: Option<Deadline>,
        reason: Reset,
    },
    Fetch(Key),
    Status(Key),
}

struct Pending {
    task: AbortHandle,
    parent: Option<Key>,
}

type Accepted = (Key, Box<Event>, RequestResult<Grant>);

pub(crate) struct Router {
    auth: AdmissionService,
    scheduled: Option<Deadline>,
    limit: usize,
    tx: mpsc::Sender<Input>,
    rx: mpsc::Receiver<Input>,
    slots: Arc<Semaphore>,
    budget: Arc<Semaphore>,
    peers: HashMap<PeerId, Peer>,
    admissions: JoinSet<Accepted>,
    pending: HashMap<Key, Pending>,
    opening: HashMap<Ticket, Opening>,
    namespaces: HashMap<Key, Publication>,
    watches: HashMap<Key, Watch>,
    sources: HashMap<Key, Source>,
    readers: HashMap<Key, Reader>,
    tracks: HashMap<FullTrackName, Track>,
    history: HashMap<Key, History>,
    lookups: HashMap<Key, Lookup>,
}

impl Router {
    pub(crate) fn new(auth: AdmissionService, limit: NonZeroUsize) -> Self {
        let limit = limit.get().min(Semaphore::MAX_PERMITS - COMMANDS);
        // Every registered peer prepays its single leave message. The same
        // FIFO orders that message after its last event, even under load.
        let (tx, rx) = mpsc::channel(limit + COMMANDS);
        Self {
            auth,
            scheduled: None,
            limit,
            tx,
            rx,
            slots: Arc::new(Semaphore::new(COMMANDS)),
            budget: Arc::new(Semaphore::new(COMMAND_BYTES)),
            peers: HashMap::new(),
            admissions: JoinSet::new(),
            pending: HashMap::new(),
            opening: HashMap::new(),
            namespaces: HashMap::new(),
            watches: HashMap::new(),
            sources: HashMap::new(),
            readers: HashMap::new(),
            tracks: HashMap::new(),
            history: HashMap::new(),
            lookups: HashMap::new(),
        }
    }

    pub(crate) fn has_capacity(&self) -> bool {
        self.peers.len() < self.limit
    }

    pub(crate) fn register(&mut self, addr: SocketAddr) -> Session {
        let id = Uuid::new_v4();
        let session_id = format!("moq-{id}");
        let (out, actions) = mpsc::channel(OUTBOX);
        let stop = CancellationToken::new();
        let leave = self
            .tx
            .clone()
            .try_reserve_owned()
            .expect("prepaid peer slot");
        self.peers.insert(
            id,
            Peer {
                addr,
                session_id: session_id.clone(),
                out,
                stop: stop.clone(),
                budget: Arc::new(Semaphore::new(OUTBOX_BYTES)),
                offers: OfferBudget::new(),
                history_flights: HashMap::new(),
                on_disconnect: Done::InternalError,
            },
        );
        Session {
            id,
            peer_addr: addr,
            session_id,
            obs: None,
            stop,
            actions,
            tx: self.tx.clone(),
            leave: Some(leave),
            slots: self.slots.clone(),
            budget: self.budget.clone(),
            readers: HashMap::new(),
            publishers: HashSet::new(),
            history_flights: HashMap::new(),
        }
    }

    fn send(&self, to: PeerId, action: Action) -> bool {
        self.send_until(to, action, None)
    }

    fn send_until(&self, to: PeerId, action: Action, expiry: Option<Deadline>) -> bool {
        let Some(peer) = self.peers.get(&to) else {
            return false;
        };
        peer.send_until(action, expiry)
    }

    fn start(&mut self, peer: PeerId, purpose: Purpose, start: Start) -> bool {
        if self.opening.len() >= MAX_PENDING {
            return false;
        }
        let ticket = Uuid::new_v4();
        let timeout = Deadline::now() + TIMEOUT;
        let expiry = match &purpose {
            Purpose::Offer { reader, .. } => reader.grant.expires_at,
            Purpose::Subscribe { grant, .. } => grant.expires_at,
            _ => None,
        };
        let deadline = expiry.map_or(timeout, |at| at.min(timeout));
        if !self.send_until(peer, Action::Start(ticket, start), Some(deadline)) {
            return false;
        }
        self.opening.insert(
            ticket,
            Opening {
                peer,
                purpose,
                deadline,
            },
        );
        true
    }

    pub(crate) async fn advance(&mut self) {
        // The socket loop may cancel this future once per packet. The next
        // expiry cannot change until a router input or completion is consumed.
        let deadline = self.scheduled.unwrap_or_else(|| self.next_deadline());
        self.scheduled = Some(deadline);
        tokio::select! {
            input = self.rx.recv() => {
                self.scheduled = None;
                let now = Deadline::now();
                if now >= deadline { self.expire(now); }
                match input {
                    Some(Input::Command(peer, cmd, _slot)) if self.peers.contains_key(&peer) => match cmd.value {
                        Command::Started { ticket, id } => self.started(peer, ticket, id),
                        Command::UpdateStarted { request_id: id, update_id } => self.update_started(Key { peer, id }, update_id),
                        Command::Event(event) => self.event(peer, event),
                        Command::Confirmed(id) => self.confirmed(Key {peer, id}),
                        Command::Retired(id, code) => self.retire(Key {peer, id}, code),
                    },
                    Some(Input::Leave(peer)) => self.leave(peer),
                    _ => {}
                }
            }
            Some(result) = self.admissions.join_next_with_id() => {
                self.scheduled = None;
                let now = Deadline::now();
                if now >= deadline { self.expire(now); }
                match result {
                    Ok((task, (key, event, result))) => self.authorized(task, key, *event, result),
                    Err(error) if error.is_cancelled() => {}
                    Err(error) => {
                        yams_diagnostics::log_task_exit!("moq.object.admission", &error);
                        if let Some((&key,_)) = self.pending.iter().find(|(_,p)| p.task.id() == error.id()) {
                            self.pending.remove(&key);
                            if let Some(peer) = self.peers.get(&key.peer) { peer.stop.cancel(); }
                        }
                    }
                }
            }
            _ = time::sleep_until(deadline) => {
                self.scheduled = None;
                self.expire(Deadline::now())
            }
        }
    }

    pub(crate) async fn shutdown(mut self) {
        self.admissions.shutdown().await;
    }
}

pub(crate) struct Session {
    id: PeerId,
    pub(super) session_id: String,
    pub(super) peer_addr: SocketAddr,
    pub(super) obs: Option<MoqSessionObs>,
    stop: CancellationToken,
    tx: mpsc::Sender<Input>,
    leave: Option<mpsc::OwnedPermit<Input>>,
    slots: Arc<Semaphore>,
    budget: Arc<Semaphore>,
    actions: mpsc::Receiver<Envelope<Action>>,
    readers: HashMap<RequestId, TrackAlias>,
    publishers: HashSet<RequestId>,
    history_flights: HashMap<RequestId, Arc<fetch::Flight>>,
}

impl Drop for Session {
    fn drop(&mut self) {
        if let Some(leave) = self.leave.take() {
            leave.send(Input::Leave(self.id));
        }
    }
}
