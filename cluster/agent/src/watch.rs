//! The node feed emits compact single-line JSON, with a blank line after each
//! record. HTTP chunks need not coincide with either lines or records.
use std::time::Duration;

use client_utils::http::HttpClientConnection;
use cluster_types::node::{Event, SNAPSHOT_BYTES};
use tokio::time::timeout;
use tokio_util::bytes::Bytes;

use crate::{AgentError, http::Connection};

const READ_IDLE: Duration = Duration::from_secs(6);

pub(super) struct Watch {
    connection: Connection,
    pending: Bytes,
}

impl Watch {
    pub(super) fn new(connection: Connection) -> Self {
        Self {
            connection,
            pending: Bytes::new(),
        }
    }

    pub(super) async fn next(&mut self) -> Result<Event, AgentError> {
        loop {
            // A complete comment is a heartbeat. A stalled partial record
            // cannot keep a stale directory in circulation indefinitely.
            if let Some(event) = timeout(READ_IDLE, self.one_record()).await?? {
                return Ok(event);
            }
        }
    }

    async fn one_record(&mut self) -> Result<Option<Event>, AgentError> {
        let mut record = Vec::new();
        loop {
            if self.pending.is_empty() {
                self.pending = self
                    .connection
                    .next_body_chunk()
                    .await?
                    .ok_or(AgentError::Eof)?;
            }
            if append_record(&mut record, &mut self.pending, SNAPSHOT_BYTES)? {
                return decode_record(&record);
            }
        }
    }
}

fn append_record(
    buffer: &mut Vec<u8>,
    chunk: &mut Bytes,
    limit: usize,
) -> Result<bool, AgentError> {
    while !chunk.is_empty() {
        let len = chunk
            .iter()
            .position(|&b| b == b'\n')
            .map_or(chunk.len(), |i| i + 1);
        if len > limit - buffer.len() {
            return Err(AgentError::Limit);
        }
        buffer.extend_from_slice(&chunk.split_to(len));
        if matches!(buffer.as_slice(), b"\n" | b"\r\n")
            || buffer.ends_with(b"\n\n")
            || buffer.ends_with(b"\n\r\n")
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn decode_record(bytes: &[u8]) -> Result<Option<Event>, AgentError> {
    let mut event = None;
    let mut data = None;
    for line in std::str::from_utf8(bytes)?.lines() {
        if line.starts_with(':') || line.is_empty() {
            continue;
        }
        let (field, value) = line.split_once(':').ok_or(AgentError::Frame)?;
        let value = value.strip_prefix(' ').unwrap_or(value);
        match field {
            "event" if event.is_none() => event = Some(value),
            "data" if data.is_none() => data = Some(value),
            _ => return Err(AgentError::Frame),
        }
    }
    match (event, data) {
        (None, None) => Ok(None),
        (Some(name), Some(json)) if !name.is_empty() => Ok(Event::decode(name, json.as_bytes())?),
        _ => Err(AgentError::Frame),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_lines_crlf_comments_and_multiple_events_share_chunks() {
        let mut record = Vec::new();
        let mut chunk = Bytes::from_static(b": tick\r\n\r\nevent: synced\r\ndat");
        assert!(append_record(&mut record, &mut chunk, 64).unwrap());
        assert!(decode_record(&record).unwrap().is_none());
        record.clear();
        assert!(!append_record(&mut record, &mut chunk, 64).unwrap());
        for &byte in b"a: {}\r\n\r" {
            assert!(!append_record(&mut record, &mut Bytes::from(vec![byte]), 64).unwrap());
        }
        let mut chunk = Bytes::from_static(b"\nevent: capacity\ndata: {}\n\n");
        assert!(append_record(&mut record, &mut chunk, 64).unwrap());
        assert!(matches!(
            decode_record(&record).unwrap(),
            Some(Event::Synced)
        ));
        record.clear();
        assert!(append_record(&mut record, &mut chunk, 64).unwrap());
        assert!(decode_record(&record).unwrap().is_none());
        assert!(chunk.is_empty());
    }

    #[test]
    fn incomplete_oversized_or_ambiguous_records_invalidate_the_feed() {
        let mut record = Vec::new();
        assert!(!append_record(&mut record, &mut Bytes::from_static(b"event"), 5).unwrap());
        assert!(matches!(
            append_record(&mut record, &mut Bytes::from_static(b": "), 5),
            Err(AgentError::Limit)
        ));
        assert!(decode_record(b"event: published\n\n").is_err());
        assert!(decode_record(b"event: synced\ndata: {}\ndata: {}\n\n").is_err());
        assert!(decode_record(b"event: published\ndata: {\n\n").is_err());
    }
}
