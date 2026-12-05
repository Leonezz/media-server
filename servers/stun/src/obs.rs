//! STUN domain probe (`RFC 8489`) encapsulating low-cardinality Prometheus metrics.

pub struct StunObs;

impl StunObs {
    #[inline]
    pub fn on_binding_request() {
        observability::counter!("yams.stun.binding_requests_total").increment(1);
    }

    #[inline]
    pub fn on_bad_request() {
        observability::counter!("yams.stun.errors_total", "code" => "400").increment(1);
    }

    #[inline]
    pub fn on_non_request() {
        observability::counter!("yams.stun.errors_total", "code" => "non_request").increment(1);
    }
}
