use std::{collections::VecDeque, convert::Infallible, time::Duration};

use axum::{
    extract::{Query, State},
    http::StatusCode,
    response::{
        IntoResponse, Response,
        sse::{Event as SseEvent, KeepAlive, Sse},
    },
};
use futures::stream;
use observability::{EventLevel, EventQuery, EventRecord};
use serde::Deserialize;

use crate::server::HttpServerContext;

use super::{apply_obs_cors, json_with_cors};

#[derive(Debug, Default, Deserialize)]
pub(crate) struct EventsQueryParams {
    pub domain: Option<String>,
    pub kind: Option<String>,
    pub node: Option<String>,
    pub stream: Option<String>,
    pub min_level: Option<String>,
    pub since_seq: Option<u64>,
    pub limit: Option<usize>,
}

fn parse_min_level(s: Option<&str>) -> Option<EventLevel> {
    s.and_then(|v| match v.to_ascii_lowercase().as_str() {
        "info" => Some(EventLevel::Info),
        "warn" | "warning" => Some(EventLevel::Warn),
        "error" | "err" => Some(EventLevel::Error),
        _ => None,
    })
}

fn event_matches_query(rec: &EventRecord, q: &EventQuery) -> bool {
    if let Some(min) = q.min_level
        && rec.level < min
    {
        return false;
    }
    if let Some(ref d) = q.domain
        && rec.domain != *d
    {
        return false;
    }
    if let Some(ref k) = q.kind
        && rec.kind != *k
    {
        return false;
    }
    if let Some(ref n) = q.node
        && rec.node.as_deref() != Some(n.as_str())
    {
        return false;
    }
    if let Some(ref s) = q.stream
        && rec.stream.as_deref() != Some(s.as_str())
    {
        return false;
    }
    if let Some(since) = q.since_seq
        && rec.seq <= since
    {
        return false;
    }
    true
}

/// `GET /rest/v1/events`
pub(crate) async fn list_events(
    State(ctx): State<HttpServerContext>,
    Query(params): Query<EventsQueryParams>,
) -> Response {
    let query = EventQuery {
        domain: params.domain,
        kind: params.kind,
        node: params.node,
        stream: params.stream,
        min_level: parse_min_level(params.min_level.as_deref()),
        since_seq: params.since_seq,
        limit: params.limit,
    };
    json_with_cors(StatusCode::OK, ctx.observability.query_events(&query))
}

/// `GET /rest/v1/events/stream` (Server-Sent Events live stream)
pub(crate) async fn stream_events(
    State(ctx): State<HttpServerContext>,
    Query(params): Query<EventsQueryParams>,
) -> Response {
    let rx = ctx.observability.subscribe_events();
    let query = EventQuery {
        domain: params.domain,
        kind: params.kind,
        node: params.node,
        stream: params.stream,
        min_level: parse_min_level(params.min_level.as_deref()),
        since_seq: params.since_seq,
        limit: params.limit,
    };

    let backlog: VecDeque<EventRecord> = if query.since_seq.is_some() {
        let mut list = ctx.observability.query_events(&query);
        list.reverse();
        list.into()
    } else {
        VecDeque::new()
    };

    let last_replayed_seq = backlog
        .back()
        .map(|r| r.seq)
        .or(query.since_seq)
        .unwrap_or(0);

    let event_stream = stream::unfold(
        (backlog, rx, query, last_replayed_seq),
        |(mut backlog, mut rx, query, mut high_water_seq)| async move {
            if let Some(rec) = backlog.pop_front() {
                high_water_seq = high_water_seq.max(rec.seq);
                if let Ok(payload) = serde_json::to_string(&rec) {
                    let evt = SseEvent::default()
                        .event("yams_event")
                        .id(rec.seq.to_string())
                        .data(payload);
                    return Some((
                        Ok::<SseEvent, Infallible>(evt),
                        (backlog, rx, query, high_water_seq),
                    ));
                }
            }

            let rx_ref = rx.as_mut()?;
            loop {
                let rec = rx_ref.recv().await?;
                if rec.seq <= high_water_seq {
                    continue;
                }
                if !event_matches_query(&rec, &query) {
                    continue;
                }
                high_water_seq = rec.seq;
                if let Ok(payload) = serde_json::to_string(&rec) {
                    let evt = SseEvent::default()
                        .event("yams_event")
                        .id(rec.seq.to_string())
                        .data(payload);
                    return Some((Ok(evt), (backlog, rx, query, high_water_seq)));
                }
            }
        },
    );

    let sse = Sse::new(event_stream).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(15))
            .text("keep-alive"),
    );
    let mut resp = sse.into_response();
    apply_obs_cors(resp.headers_mut());
    resp
}
