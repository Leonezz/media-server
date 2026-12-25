//! A listener counts HTTP requests. A CMAF window counts only responses bound
//! to that instance. Neither count is a count of viewers or TCP connections.
use std::{
    collections::BTreeMap,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use axum::http::StatusCode;
use observability::{Counter, LatencyStats, LatencyWindow, RateWindow};
use serde::{Deserialize, Serialize};

use crate::sessions::cmaf_packager::obs::probe::WindowArchive;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Protocol {
    Flv,
    Fmp4,
    Hls,
    Dash,
    CmafIngest,
}

impl Protocol {
    pub(crate) const PLAYBACK: [Self; 4] = [Self::Flv, Self::Fmp4, Self::Hls, Self::Dash];

    pub(super) fn from_route(route: &str) -> Option<Self> {
        let mut parts = route.split('/').skip(1);
        match parts.next()? {
            "live_stream" => Some(Self::Flv),
            "fmp4" => Some(Self::Fmp4),
            "hls" => Some(Self::Hls),
            "dash" => Some(Self::Dash),
            "cmaf" => Some(Self::CmafIngest),
            "ws" if parts.next() == Some("v1") => match parts.next()? {
                "flv" => Some(Self::Flv),
                "fmp4" => Some(Self::Fmp4),
                _ => None,
            },
            _ => None,
        }
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Flv => "httpflv",
            Self::Fmp4 => "httpfmp4",
            Self::Hls => "hls",
            Self::Dash => "dash",
            Self::CmafIngest => "cmaf_ingest",
        }
    }

    pub(super) fn on_status(self, status: StatusCode, dash: Option<(&'static str, &'static str)>) {
        let name = match self {
            Self::Flv => "yams.httpflv.requests_total",
            Self::Fmp4 => "yams.httpfmp4.requests_total",
            Self::Hls => "yams.hls.requests_total",
            Self::CmafIngest => "yams.cmaf_ingest.requests_total",
            Self::Dash => {
                let (asset, stage) = dash.unwrap_or(("other", "pre_bind"));
                observability::counter!(
                    "yams.dash.requests_total",
                    "asset" => asset,
                    "stage" => stage,
                    "status" => status.as_str().to_owned(),
                )
                .increment(1);
                return;
            }
        };
        observability::counter!(name, "status" => status.as_str().to_owned()).increment(1);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Outcome {
    Completed,
    Failed,
    Dropped,
    GrantExpired,
    Shutdown,
    TimedOut,
}

impl Outcome {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Dropped => "dropped",
            Self::GrantExpired => "grant_expired",
            Self::Shutdown => "shutdown",
            Self::TimedOut => "timed_out",
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DeliverySnapshot {
    pub requests: u64,
    pub requests_per_sec: f64,
    pub request_errors: u64,
    pub cancelled_before_headers: u64,
    pub active_bodies: u64,
    pub body_bytes: u64,
    pub body_kbps: f64,
    pub first_byte: LatencyStats,
    pub completed: u64,
    pub failed: u64,
    pub dropped: u64,
    pub grant_expired: u64,
    pub shutdown: u64,
    pub timed_out: u64,
}

#[derive(Debug, Default)]
pub(super) struct DeliveryStats {
    requests: RateWindow,
    request_errors: Counter,
    cancelled_before_headers: Counter,
    active_bodies: AtomicU64,
    bytes: RateWindow,
    first_byte: LatencyWindow,
    completed: Counter,
    failed: Counter,
    dropped: Counter,
    grant_expired: Counter,
    shutdown: Counter,
    timed_out: Counter,
}

impl DeliveryStats {
    pub(super) fn begin(&self) {
        self.active_bodies.fetch_add(1, Ordering::Relaxed);
    }

    pub(super) fn chunk(&self, bytes: u64, first_byte: Option<Duration>) {
        self.bytes.add(bytes);
        if let Some(duration) = first_byte {
            self.first_byte.record(duration);
        }
    }

    pub(super) fn finish(&self, end: Outcome) {
        self.active_bodies.fetch_sub(1, Ordering::Relaxed);
        match end {
            Outcome::Completed => &self.completed,
            Outcome::Failed => &self.failed,
            Outcome::Dropped => &self.dropped,
            Outcome::GrantExpired => &self.grant_expired,
            Outcome::Shutdown => &self.shutdown,
            Outcome::TimedOut => &self.timed_out,
        }
        .inc();
    }

    pub(super) fn snapshot(&self, now: Instant) -> DeliverySnapshot {
        let requests = self.requests.snapshot(now);
        let bytes = self.bytes.snapshot(now);
        DeliverySnapshot {
            requests: requests.total,
            requests_per_sec: requests.per_sec,
            request_errors: self.request_errors.get(),
            cancelled_before_headers: self.cancelled_before_headers.get(),
            active_bodies: self.active_bodies.load(Ordering::Relaxed),
            body_bytes: bytes.total,
            body_kbps: bytes.kbps(),
            first_byte: self.first_byte.snapshot(),
            completed: self.completed.get(),
            failed: self.failed.get(),
            dropped: self.dropped.get(),
            grant_expired: self.grant_expired.get(),
            shutdown: self.shutdown.get(),
            timed_out: self.timed_out.get(),
        }
    }
}

// Slots are fixed at construction. Disabled listeners and unused variants do
// not allocate rate windows. Clones never retain a session or its media.
#[derive(Debug, Clone, Default)]
pub(crate) struct WindowDelivery {
    hls: Arc<OnceLock<Arc<DeliveryStats>>>,
    dash: Arc<OnceLock<Arc<DeliveryStats>>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WindowDeliverySnapshot {
    pub hls: DeliverySnapshot,
    pub dash: DeliverySnapshot,
}

impl WindowDelivery {
    fn for_protocol(&self, protocol: Protocol) -> Option<Arc<DeliveryStats>> {
        let slot = match protocol {
            Protocol::Hls => &self.hls,
            Protocol::Dash => &self.dash,
            _ => return None,
        };
        Some(slot.get_or_init(Default::default).clone())
    }

    pub(crate) fn snapshot(&self, now: Instant) -> WindowDeliverySnapshot {
        WindowDeliverySnapshot {
            hls: self.hls.get().map(|s| s.snapshot(now)).unwrap_or_default(),
            dash: self.dash.get().map(|s| s.snapshot(now)).unwrap_or_default(),
        }
    }
}

struct BoundWindow {
    instance_id: String,
    stats: Arc<DeliveryStats>,
    _archive: Arc<WindowArchive>,
}

/// An exact asset binds once, before waiting for its data. The outer request
/// keeps the binding even if shutdown drops the handler to produce a 503.
#[derive(Clone)]
pub(crate) struct WindowRequest {
    protocol: Protocol,
    binding: Arc<OnceLock<BoundWindow>>,
}

impl WindowRequest {
    pub(crate) fn bind(
        &self,
        delivery: &WindowDelivery,
        instance_id: &str,
        archive: Arc<WindowArchive>,
    ) {
        if let Some(stats) = delivery.for_protocol(self.protocol) {
            self.binding.get_or_init(|| {
                stats.requests.add(1);
                BoundWindow {
                    instance_id: instance_id.to_owned(),
                    stats,
                    _archive: archive,
                }
            });
        }
    }

    pub(crate) fn instance_id(&self) -> Option<&str> {
        self.binding.get().map(|w| w.instance_id.as_str())
    }
}

pub(super) struct RequestScopes {
    pub(super) protocol: Protocol,
    listener: Option<Arc<DeliveryStats>>,
    window: Option<WindowRequest>,
    dash_asset: Option<&'static str>,
}

impl RequestScopes {
    pub(super) fn iter(&self) -> impl Iterator<Item = &DeliveryStats> {
        self.listener.as_deref().into_iter().chain(
            self.window
                .as_ref()
                .and_then(|w| w.binding.get())
                .map(|w| w.stats.as_ref()),
        )
    }
}

/// Only the middleware owns the terminal HTTP status. A dropped future has
/// no status, and a successful playback response transfers ownership to Body.
pub(super) struct PendingRequest(Option<RequestScopes>);

impl PendingRequest {
    pub(super) fn new(
        protocol: Protocol,
        listener: Option<Arc<DeliveryStats>>,
        dash_asset: Option<&'static str>,
    ) -> Self {
        if let Some(stats) = &listener {
            stats.requests.add(1);
        }
        let window = matches!(protocol, Protocol::Hls | Protocol::Dash).then(|| WindowRequest {
            protocol,
            binding: Arc::default(),
        });
        Self(Some(RequestScopes {
            protocol,
            listener,
            window,
            dash_asset,
        }))
    }

    pub(super) fn window(&self) -> Option<WindowRequest> {
        self.0.as_ref()?.window.clone()
    }

    pub(super) fn on_status(mut self, status: StatusCode) -> Option<RequestScopes> {
        let scopes = self.0.take()?;
        if scopes.protocol == Protocol::Dash {
            let asset = scopes.dash_asset.unwrap_or("other");
            let instance_id = scopes.window.as_ref().and_then(WindowRequest::instance_id);
            let stage = if instance_id.is_some() {
                "bound"
            } else {
                "pre_bind"
            };
            scopes.protocol.on_status(status, Some((asset, stage)));
            if let Some(instance_id) = instance_id {
                tracing::debug!(
                    operation = "dash.request",
                    asset,
                    stage,
                    status = status.as_u16(),
                    instance_id,
                    "DASH request completed"
                );
            } else {
                tracing::debug!(
                    operation = "dash.request",
                    asset,
                    stage,
                    status = status.as_u16(),
                    "DASH request completed"
                );
            }
        } else {
            scopes.protocol.on_status(status, None);
        }
        if status == StatusCode::SWITCHING_PROTOCOLS {
            return None;
        }
        if !status.is_success() {
            for stats in scopes.iter() {
                stats.request_errors.inc();
            }
            return None;
        }
        scopes.listener.is_some().then_some(scopes)
    }
}

impl Drop for PendingRequest {
    fn drop(&mut self) {
        if let Some(scopes) = self.0.take() {
            for stats in scopes.iter() {
                stats.cancelled_before_headers.inc();
            }
            observability::counter!("yams_http_requests_cancelled_before_headers_total",
                "protocol" => scopes.protocol.name())
            .increment(1);
        }
    }
}

#[derive(Clone)]
pub(crate) struct ListenerDelivery(Arc<BTreeMap<Protocol, Arc<DeliveryStats>>>);

impl ListenerDelivery {
    pub(super) fn new(enabled: bool) -> Self {
        let mut map = BTreeMap::new();
        if enabled {
            for p in Protocol::PLAYBACK {
                map.insert(p, Arc::default());
            }
        }
        Self(Arc::new(map))
    }

    pub(super) fn for_protocol(&self, protocol: Protocol) -> Option<Arc<DeliveryStats>> {
        self.0.get(&protocol).cloned()
    }

    pub(crate) fn snapshot(&self) -> BTreeMap<&'static str, DeliverySnapshot> {
        let now = Instant::now();
        self.0
            .iter()
            .map(|(p, stats)| (p.name(), stats.snapshot(now)))
            .collect()
    }
}
