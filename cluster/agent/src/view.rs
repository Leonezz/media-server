//! Keep one row per local stream. The catalog and the source within a
//! publication generation have independent revision domains.
use std::collections::HashMap;

use cluster_types::{
    Endpoint, HttpMedia, MAX_STREAMS, NodeReport, Protocol, Protocols, Stream,
    node::{Event, Key, Phase, ServerInfo, ServerState, Snapshot},
};
use stream_types::{PublicationId, StreamIdentifier};
use uuid::Uuid;

use crate::AgentError;

pub(super) struct View {
    pub(super) instance: Uuid,
    server_revision: u64,
    protocols: Protocols,
    catalog: u64,
    rows: HashMap<StreamIdentifier, Row>,
}

struct Row {
    id: PublicationId,
    phase: Phase,
    source_revision: u64,
    ready: bool,
}

impl View {
    pub(super) fn try_new(info: &ServerInfo, snapshot: Snapshot) -> Result<Self, AgentError> {
        if snapshot.state != ServerState::Ready || !snapshot.matches(info) {
            return Err(AgentError::State);
        }
        let mut view = Self {
            instance: snapshot.instance_id,
            server_revision: snapshot.server_revision,
            protocols: Protocols {
                rtmp: Endpoint::new(info.rtmp_port()),
                http: Endpoint::new(info.httpflv_port()),
            },
            catalog: snapshot.publications.revision,
            rows: HashMap::new(),
        };
        for item in snapshot.publications.items {
            view.insert(
                item.key,
                item.phase,
                item.source_revision,
                item.tracks.ready(),
            )?;
        }
        Ok(view)
    }

    fn insert(
        &mut self,
        key: Key,
        phase: Phase,
        source_revision: u64,
        ready: bool,
    ) -> Result<(), AgentError> {
        if self.rows.len() >= MAX_STREAMS {
            return Err(AgentError::Limit);
        }
        let row = Row {
            id: key.publication_id,
            phase,
            source_revision,
            ready,
        };
        if self.rows.insert(key.stream_id, row).is_some() {
            // No valid center snapshot or ordered feed has two owners of a name.
            return Err(AgentError::State);
        }
        Ok(())
    }

    fn current(&mut self, key: &Key) -> Option<&mut Row> {
        self.rows
            .get_mut(&key.stream_id)
            .filter(|row| row.id == key.publication_id)
    }

    /// Only a visible change requires a new scheduling report.
    pub(super) fn apply(&mut self, event: Event) -> Result<bool, AgentError> {
        match event {
            Event::Published(fact) if fact.catalog_revision > self.catalog => {
                self.catalog = fact.catalog_revision;
                self.insert(fact.key, Phase::Active, 0, fact.tracks.ready())?;
                Ok(true)
            }
            Event::Closing(fact) if fact.catalog_revision > self.catalog => {
                self.catalog = fact.catalog_revision;
                if let Some(row) = self.current(&fact.key) {
                    row.phase = Phase::Closing;
                    return Ok(true);
                }
                Ok(false)
            }
            Event::Unpublished(fact) if fact.catalog_revision > self.catalog => {
                self.catalog = fact.catalog_revision;
                if self.current(&fact.key).is_some() {
                    self.rows.remove(&fact.key.stream_id);
                    return Ok(true);
                }
                Ok(false)
            }
            Event::TracksChanged(fact) => {
                if let Some(row) = self.current(&fact.key)
                    && row.phase == Phase::Active
                    && fact.source_revision > row.source_revision
                {
                    row.source_revision = fact.source_revision;
                    let ready = fact.tracks.ready();
                    return Ok(std::mem::replace(&mut row.ready, ready) != ready);
                }
                Ok(false)
            }
            Event::ServerChanged(server) if server.server_revision > self.server_revision => {
                if server.state != ServerState::Ready {
                    return Err(AgentError::NotReady);
                }
                self.server_revision = server.server_revision;
                Ok(false)
            }
            Event::Snapshot(_) | Event::Synced => Err(AgentError::State),
            _ => Ok(false),
        }
    }

    pub(super) fn report(&self) -> NodeReport {
        let playback = if self.protocols.http.port().is_some() {
            vec![Protocol::HttpFlv]
        } else {
            Vec::new()
        };
        NodeReport::Ready {
            protocols: self.protocols,
            http_media: HttpMedia { playback },
            streams: self
                .rows
                .iter()
                .map(|(key, row)| Stream {
                    key: key.clone(),
                    publication_id: row.id,
                    ready: row.phase == Phase::Active && row.ready,
                })
                .collect(),
        }
    }
}
